//! Capture from a mutter screen-cast PipeWire node, encode to H.264.
//!
//! With `gst-plugin-va` hardware encoding:
//!
//! ```text
//! pipewiresrc -> videorate -> vapostproc (VAMemory NV12) -> vah264enc -> h264parse -> appsink
//! ```
//!
//! With software encoding (`x264enc` / `openh264enc`):
//!
//! ```text
//! pipewiresrc -> videorate -> videoconvert -> videoscale (I420) -> <encoder> -> h264parse -> appsink
//! ```
//!
//! Keyframes have their SPS VUI rewritten in flight via [`sps`] so `max_num_reorder_frames = 0`
//! and `max_dec_frame_buffering = 1`, enabling zero-reorder-buffer output on Android
//! `MediaCodec` decoders even when `KEY_LOW_LATENCY` is unsupported. Non-SPS frames
//! pass out of `appsink` zero-copy via `Bytes::from_owner`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app::AppSink;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

mod encoder;
mod sps;
pub use encoder::Encoder;

/// Shallow queue on purpose: combined with client-side latest-frame overwrite and
/// RFI recovery, stale frames are discarded before ever entering the USB socket.
const FRAME_QUEUE_DEPTH: usize = 2;

/// Zero-copy wrapper turning a readable GStreamer buffer mapping into [`Bytes`].
struct MappedGstBuffer(gst::MappedBuffer<gst::buffer::Readable>);

impl AsRef<[u8]> for MappedGstBuffer {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("GStreamer init failed: {0}")]
    Init(#[from] gst::glib::Error),

    #[error(
        "no usable H.264 encoder found. Install gstreamer1-plugins-bad-free (for vah264enc), \
         gstreamer1-plugins-ugly (for x264enc), or gstreamer1-plugin-openh264."
    )]
    NoEncoder,

    #[error("could not build the '{element}' element -- is its GStreamer plugin installed?")]
    ElementMissing { element: &'static str },

    #[error("GStreamer pipeline error: {0}")]
    Pipeline(String),

    #[error("failed to link the pipeline: {0}")]
    Link(#[from] gst::glib::BoolError),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone)]
pub struct VideoConfig {
    pub width: u32,
    pub height: u32,
    pub framerate: u32,
    pub bitrate_kbps: u32,
    /// Constrain `pipewiresrc` negotiation to `width` × `height`.
    ///
    /// Needed for virtual monitors on GNOME 46–49, where mutter's `RecordVirtual`
    /// sizes the virtual output from the PipeWire consumer's caps rather than D-Bus
    /// `modes`. Set to `false` when mirroring an existing physical monitor so its
    /// native mode can be captured and scaled downstream.
    pub pin_source_size: bool,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            framerate: 60,
            bitrate_kbps: 15_000,
            pin_source_size: true,
        }
    }
}

/// One encoded access unit.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub data: Bytes,
    pub pts_us: u64,
    pub keyframe: bool,
    /// Set when one or more preceding encoded frames were dropped on the host
    /// before reaching the transport, signalling broken P-frame references.
    pub discontinuity: bool,
}

/// Counters for the UI's statistics panel and the adaptive controller.
#[derive(Debug, Default)]
pub struct VideoStats {
    pub frames_encoded: AtomicU64,
    pub frames_dropped: AtomicU64,
    pub bytes_encoded: AtomicU64,
}

impl VideoStats {
    /// `(encoded, dropped, bytes)`
    pub fn snapshot(&self) -> (u64, u64, u64) {
        (
            self.frames_encoded.load(Ordering::Relaxed),
            self.frames_dropped.load(Ordering::Relaxed),
            self.bytes_encoded.load(Ordering::Relaxed),
        )
    }
}

pub struct VideoPipeline {
    pipeline: gst::Pipeline,
    encoder_element: gst::Element,
    encoder: Encoder,
    stats: Arc<VideoStats>,
    paused: Arc<AtomicBool>,
    errored: Arc<AtomicBool>,
    config: VideoConfig,
}

impl VideoPipeline {
    /// Builds the pipeline for a mutter PipeWire node. Call [`start`](Self::start)
    /// to begin producing frames.
    pub fn new(node_id: u32, config: VideoConfig) -> Result<(Self, mpsc::Receiver<EncodedFrame>)> {
        gst::init()?;

        let encoder = Encoder::detect().ok_or(Error::NoEncoder)?;
        let stats = Arc::new(VideoStats::default());
        let pipeline = gst::Pipeline::with_name("extraspace-display");

        let make = |name: &'static str| -> Result<gst::Element> {
            gst::ElementFactory::make(name)
                .build()
                .map_err(|_| Error::ElementMissing { element: name })
        };
        let caps_filter = |caps: gst::Caps| -> Result<gst::Element> {
            gst::ElementFactory::make("capsfilter")
                .property("caps", caps)
                .build()
                .map_err(|_| Error::ElementMissing {
                    element: "capsfilter",
                })
        };

        let src = gst::ElementFactory::make("pipewiresrc")
            .property("path", node_id.to_string())
            // Screen-cast buffers do not carry timestamps useful to us.
            .property("do-timestamp", true)
            .build()
            .map_err(|_| Error::ElementMissing {
                element: "pipewiresrc",
            })?;

        // Emit up to 100 ms (~5 tiny P-skip frames) when damage stops so legacy
        // OMX decoders without `KEY_LOW_LATENCY` flush the final cursor/typing
        // frame onto the panel, then go completely silent while idle.
        let rate = gst::ElementFactory::make("videorate")
            .property("skip-to-first", true)
            .property("max-duplication-time", 100_000_000u64)
            .build()
            .map_err(|_| Error::ElementMissing {
                element: "videorate",
            })?;

        // Deliberately keep `video/x-raw` (SystemMemory) here rather than
        // `any_features()`: on Mesa radeonsi drivers, mutter's PipeWire stream
        // negotiates `memory:DMABuf` `AR24` with a tiled modifier that
        // `vapostproc` advertises but `vaCreateSurfaces` then rejects at runtime. SystemMemory `BGRx` from PipeWire uploads cleanly into
        // `vapostproc` -> `memory:VAMemory` NV12 -> `vah264enc`.
        let mut rate_caps_builder = gst::Caps::builder("video/x-raw")
            .field("framerate", gst::Fraction::new(config.framerate as i32, 1));
        if config.pin_source_size {
            rate_caps_builder = rate_caps_builder
                .field("width", config.width as i32)
                .field("height", config.height as i32);
        }
        let rate_caps = caps_filter(rate_caps_builder.build())?;

        let use_vapostproc = encoder.is_va() && gst::ElementFactory::find("vapostproc").is_some();

        let encoder_element = encoder.build(config.bitrate_kbps, config.framerate)?;

        // Force Constrained Baseline (`profile_idc = 66`) whenever the encoder
        // supports it (all four supported encoders do): legacy OMX decoders such
        // as `OMX.MTK.VIDEO.DECODER.AVC` hold a 5-frame DPB reorder queue on High
        // profile even when VUI `max_num_reorder_frames = 0`, whereas Baseline
        // triggers their zero-reorder hardware fast path (`queue = 0`).
        let supports_cb = encoder_element
            .static_pad("src")
            .map(|p| {
                let cb = gst::Caps::builder("video/x-h264")
                    .field("profile", "constrained-baseline")
                    .build();
                p.query_caps(Some(&cb)).is_any() || !p.query_caps(Some(&cb)).is_empty()
            })
            .unwrap_or(false);
        let profile_caps = caps_filter(if supports_cb {
            gst::Caps::builder("video/x-h264")
                .field("profile", "constrained-baseline")
                .build()
        } else {
            gst::Caps::builder("video/x-h264").build()
        })?;

        let parse = gst::ElementFactory::make("h264parse")
            // Repeat SPS/PPS on every keyframe / RFI recovery point.
            .property("config-interval", -1i32)
            .build()
            .map_err(|_| Error::ElementMissing {
                element: "h264parse",
            })?;

        let parse_caps = caps_filter(
            gst::Caps::builder("video/x-h264")
                .field("stream-format", "byte-stream")
                .field("alignment", "au")
                .build(),
        )?;

        let appsink = AppSink::builder()
            .name("frames")
            .max_buffers(1)
            .drop(true)
            // Push frames out as fast as they are encoded; do not pace to the clock.
            .sync(false)
            .build();

        if use_vapostproc {
            let postproc = gst::ElementFactory::make("vapostproc")
                .property("add-borders", true)
                .property("qos", false)
                .property_from_str("scale-method", "fast")
                .build()
                .map_err(|_| Error::ElementMissing {
                    element: "vapostproc",
                })?;
            let convert_caps = caps_filter(
                gst::Caps::builder_full()
                    .structure_with_features(
                        gst::Structure::builder("video/x-raw")
                            .field("format", encoder.input_format())
                            .field("width", config.width as i32)
                            .field("height", config.height as i32)
                            .build(),
                        gst::CapsFeatures::new(["memory:VAMemory"]),
                    )
                    .build(),
            )?;

            let elements = [
                &src,
                &rate,
                &rate_caps,
                &postproc,
                &convert_caps,
                &encoder_element,
                &profile_caps,
                &parse,
                &parse_caps,
                appsink.upcast_ref(),
            ];
            pipeline.add_many(elements)?;
            gst::Element::link_many(elements)?;
        } else {
            let convert = make("videoconvert")?;
            let scale = gst::ElementFactory::make("videoscale")
                .property("add-borders", true)
                .build()
                .map_err(|_| Error::ElementMissing {
                    element: "videoscale",
                })?;
            let convert_caps = caps_filter(
                gst::Caps::builder("video/x-raw")
                    .field("format", encoder.input_format())
                    .field("width", config.width as i32)
                    .field("height", config.height as i32)
                    .build(),
            )?;

            let elements = [
                &src,
                &rate,
                &rate_caps,
                &convert,
                &scale,
                &convert_caps,
                &encoder_element,
                &profile_caps,
                &parse,
                &parse_caps,
                appsink.upcast_ref(),
            ];
            pipeline.add_many(elements)?;
            gst::Element::link_many(elements)?;
        }

        let (tx, rx) = mpsc::channel(FRAME_QUEUE_DEPTH);
        let sink_stats = Arc::clone(&stats);
        let paused = Arc::new(AtomicBool::new(false));
        let sink_paused = Arc::clone(&paused);
        let pending_discontinuity = Arc::new(AtomicBool::new(false));
        let sink_encoder_weak = encoder_element.downgrade();

        appsink.set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    if sink_paused.load(Ordering::Relaxed) {
                        pending_discontinuity.store(true, Ordering::Relaxed);
                        return Ok(gst::FlowSuccess::Ok);
                    }
                    let buffer = sample.buffer_owned().ok_or(gst::FlowError::Error)?;

                    let keyframe = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                    let pts_us = buffer.pts().map(|t| t.useconds()).unwrap_or(0);
                    let mapped = buffer
                        .into_mapped_buffer_readable()
                        .map_err(|_| gst::FlowError::Error)?;
                    let byte_len = mapped.len() as u64;

                    // Rewrite SPS VUI on keyframes (or any AU containing an SPS) to
                    // enforce max_num_reorder_frames = 0 and max_dec_frame_buffering = 1;
                    // otherwise hand the mapped GStreamer buffer straight to Tokio
                    // with zero heap copies.
                    let data = if keyframe {
                        sps::rewrite_annexb_sps_zero_reorder(mapped.as_slice())
                            .unwrap_or_else(|| Bytes::from_owner(MappedGstBuffer(mapped)))
                    } else {
                        Bytes::from_owner(MappedGstBuffer(mapped))
                    };

                    let discontinuity = if keyframe {
                        // An IDR frame restores reference integrity on its own.
                        pending_discontinuity.store(false, Ordering::Relaxed);
                        false
                    } else {
                        pending_discontinuity.swap(false, Ordering::Relaxed)
                    };

                    let frame = EncodedFrame {
                        data,
                        pts_us,
                        keyframe,
                        discontinuity,
                    };

                    sink_stats
                        .bytes_encoded
                        .fetch_add(byte_len, Ordering::Relaxed);
                    match tx.try_send(frame) {
                        Ok(()) => {
                            sink_stats.frames_encoded.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(mpsc::error::TrySendError::Full(dropped_frame)) => {
                            // Transport is behind: drop now to bound latency, mark
                            // reference discontinuity, and ask the encoder for an
                            // immediate recovery keyframe.
                            sink_stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
                            if dropped_frame.discontinuity || !dropped_frame.keyframe {
                                pending_discontinuity.store(true, Ordering::Relaxed);
                            }
                            if let Some(enc) = sink_encoder_weak.upgrade() {
                                send_force_keyframe(&enc);
                            }
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            return Err(gst::FlowError::Eos);
                        }
                    }
                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );

        info!(
            node_id,
            encoder = encoder.element_name(),
            vapostproc = use_vapostproc,
            width = config.width,
            height = config.height,
            framerate = config.framerate,
            bitrate_kbps = config.bitrate_kbps,
            "display pipeline built"
        );

        Ok((
            Self {
                pipeline,
                encoder_element,
                encoder,
                stats,
                paused,
                errored: Arc::new(AtomicBool::new(false)),
                config,
            },
            rx,
        ))
    }

    pub fn start(&self) -> Result<()> {
        self.paused.store(false, Ordering::SeqCst);
        self.errored.store(false, Ordering::SeqCst);
        self.watch_bus();
        self.pipeline
            .set_state(gst::State::Playing)
            .map_err(|e| Error::Pipeline(e.to_string()))?;
        Ok(())
    }

    /// Transitions the GStreamer pipeline to [`gst::State::Paused`] while keeping
    /// the PipeWire stream connected when the Mutter session remains alive.
    ///
    /// If Mutter already tore down the PipeWire target node (GNOME screen lock's
    /// `inhibit_remote_access`), releases the dead pipeline to `Null` cleanly so
    /// the session loop can hot-swap a fresh display on unlock.
    pub fn pause(&self) -> Result<()> {
        if !self.paused.swap(true, Ordering::SeqCst) {
            if self.errored.load(Ordering::SeqCst) {
                let _ = self.pipeline.set_state(gst::State::Null);
                debug!("display pipeline marked paused after compositor node teardown");
                return Ok(());
            }
            match self.pipeline.set_state(gst::State::Paused) {
                Ok(_) => info!("display pipeline paused (gst::State::Paused)"),
                Err(e) => {
                    self.errored.store(true, Ordering::SeqCst);
                    let _ = self.pipeline.set_state(gst::State::Null);
                    debug!(error = %e, "could not pause pipeline cleanly; marked for rebuild on unlock");
                }
            }
        }
        Ok(())
    }

    /// Transitions the GStreamer pipeline back to [`gst::State::Playing`] and
    /// immediately requests an IDR keyframe so the tablet resumes cleanly.
    pub fn resume(&self) -> Result<()> {
        if self.errored.load(Ordering::SeqCst) {
            return Err(Error::Pipeline(
                "PipeWire target node was closed by compositor".into(),
            ));
        }
        if self.paused.swap(false, Ordering::SeqCst) {
            self.pipeline.set_state(gst::State::Playing).map_err(|e| {
                self.errored.store(true, Ordering::SeqCst);
                Error::Pipeline(e.to_string())
            })?;
            self.request_keyframe();
            info!("display pipeline resumed (gst::State::Playing)");
        }
        Ok(())
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn has_error(&self) -> bool {
        self.errored.load(Ordering::SeqCst)
    }

    pub fn stop(&self) {
        self.paused.store(false, Ordering::SeqCst);
        if let Err(e) = self.pipeline.set_state(gst::State::Null) {
            warn!(error = %e, "pipeline did not stop cleanly");
        }
    }

    /// Adjusts bitrate on the running pipeline; the adaptive controller's lever.
    pub fn set_bitrate(&self, kbps: u32) {
        self.encoder.set_bitrate(&self.encoder_element, kbps);
        debug!(kbps, "bitrate updated");
    }

    /// Asks the encoder for an immediate IDR keyframe with SPS/PPS headers. Used
    /// on initial connect and whenever the tablet sends an RFI message.
    pub fn request_keyframe(&self) {
        if !send_force_keyframe(&self.encoder_element) {
            debug!("encoder did not accept the force-keyframe request");
        }
    }

    pub fn stats(&self) -> &Arc<VideoStats> {
        &self.stats
    }

    pub fn encoder(&self) -> Encoder {
        self.encoder
    }

    pub fn config(&self) -> &VideoConfig {
        &self.config
    }

    /// Logs asynchronous pipeline errors, which otherwise surface only as a
    /// silently stalled stream.
    fn watch_bus(&self) {
        let Some(bus) = self.pipeline.bus() else {
            return;
        };
        let paused = Arc::clone(&self.paused);
        let errored = Arc::clone(&self.errored);
        std::thread::spawn(move || {
            for msg in bus.iter_timed(gst::ClockTime::NONE) {
                match msg.view() {
                    gst::MessageView::Error(e) => {
                        errored.store(true, Ordering::SeqCst);
                        let err_msg = e.error().to_string();
                        if paused.load(Ordering::SeqCst) || err_msg.contains("target not found") {
                            // GNOME Shell's `inhibit_remote_access()` tears down the
                            // PipeWire target node right as the lock screen activates;
                            // the session loop hot-rebuilds the display on unlock.
                            debug!(
                                source = ?e.src().map(|s| s.path_string()),
                                error = %err_msg,
                                "PipeWire target closed by compositor (lock screen); awaiting unlock"
                            );
                        } else {
                            error!(
                                source = ?e.src().map(|s| s.path_string()),
                                error = %err_msg,
                                debug = ?e.debug(),
                                "pipeline error"
                            );
                        }
                        break;
                    }
                    gst::MessageView::Warning(w) => {
                        warn!(warning = %w.error(), "pipeline warning");
                    }
                    gst::MessageView::Eos(_) => {
                        info!("pipeline reached end of stream");
                        break;
                    }
                    _ => {}
                }
            }
        });
    }
}

fn send_force_keyframe(encoder_element: &gst::Element) -> bool {
    let structure = gst::Structure::builder("GstForceKeyUnit")
        .field("all-headers", true)
        .build();
    if let Some(src_pad) = encoder_element.static_pad("src") {
        if src_pad.send_event(gst::event::CustomUpstream::new(structure.clone())) {
            return true;
        }
    }
    encoder_element.send_event(gst::event::CustomUpstream::new(structure))
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        self.stop();
    }
}
