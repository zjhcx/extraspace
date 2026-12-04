//! Picking an H.264 encoder at runtime.
//!
//! Hardware encoding via `gst-plugin-va` (`vah264enc` / `vah264lpenc`) is
//! preferred whenever a VA-API device with bitrate rate control (CBR/VBR) is
//! available, offloading both colour conversion (`vapostproc` in `VAMemory`) and
//! H.264 encoding to the GPU. Otherwise we fall back to `x264enc` and then
//! `openh264enc`.
//!
//! All encoders are configured for **zero reorder buffering** (`b-frames = 0`,
//! `ref = 1`), **intra refresh** (rolling intra macroblocks where supported plus
//! multi-slice MBBRC smoothing), and **RFI-driven keyframe recovery** so steady
//! streaming avoids periodic large IDR frame spikes while recovering within one
//! round trip whenever the client reports a lost or overwritten frame.

use gst::prelude::*;
use gstreamer as gst;
use tracing::{debug, info, warn};

/// Steady-state GOP / intra-refresh cycle in frames. Because the tablet sends an
/// explicit RFI whenever a reference frame is lost or overwritten (and the host
/// forces an IDR on every attach), we no longer need a tiny 24-frame GOP hammering
/// full-screen IDR spikes 2.5 times per second at 60 fps.
const STEADY_GOP_FRAMES: u32 = 180;

/// Periodic intra-refresh wave length when rolling intra refresh is supported.
const INTRA_REFRESH_WAVE_FRAMES: u32 = 60;

/// An H.264 encoder we know how to drive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoder {
    /// Preferred: VA-API hardware encoder from `gst-plugin-va` (AMD VCN / Intel iHD).
    VaH264,
    /// Intel low-power (VDENC) VA-API hardware encoder from `gst-plugin-va`.
    VaH264Lp,
    /// Fast software encoder with periodic intra refresh and accurate rate control.
    X264,
    /// Fallback software encoder that ships out of the box on major distros.
    OpenH264,
}

impl Encoder {
    pub fn element_name(self) -> &'static str {
        match self {
            Self::VaH264 => "vah264enc",
            Self::VaH264Lp => "vah264lpenc",
            Self::X264 => "x264enc",
            Self::OpenH264 => "openh264enc",
        }
    }

    pub fn human_name(self) -> &'static str {
        match self {
            Self::VaH264 => "VA-API H.264 (hardware)",
            Self::VaH264Lp => "VA-API H.264 LP (hardware)",
            Self::X264 => "x264 (software)",
            Self::OpenH264 => "OpenH264 (software, fallback)",
        }
    }

    /// Whether this encoder is backed by `gst-plugin-va`.
    pub fn is_va(self) -> bool {
        matches!(self, Self::VaH264 | Self::VaH264Lp)
    }

    /// Raw pixel format expected on the encoder's sink pad.
    pub fn input_format(self) -> &'static str {
        match self {
            Self::VaH264 | Self::VaH264Lp => "NV12",
            Self::X264 | Self::OpenH264 => "I420",
        }
    }

    /// Encoders in descending order of preference.
    pub const PREFERENCE: [Encoder; 4] = [
        Encoder::VaH264,
        Encoder::VaH264Lp,
        Encoder::X264,
        Encoder::OpenH264,
    ];

    /// Whether this encoder's element is registered and usable for adaptive
    /// bitrate streaming on the local GStreamer install.
    pub fn is_available(self) -> bool {
        if gst::ElementFactory::find(self.element_name()).is_none() {
            return false;
        }
        if self.is_va() {
            // `gst-plugin-va` registers elements per GPU capability; a CQP-only
            // slice exposes neither `bitrate` nor CBR/VBR on `rate-control`.
            let Ok(element) = gst::ElementFactory::make(self.element_name()).build() else {
                return false;
            };
            return element.find_property("bitrate").is_some()
                && va_rate_control_nick(&element).is_some();
        }
        true
    }

    /// Best encoder present on this machine.
    pub fn detect() -> Option<Self> {
        let found = Self::PREFERENCE.into_iter().find(|e| e.is_available());
        match found {
            Some(Self::VaH264) => info!("using vah264enc (gst-plugin-va hardware encoding)"),
            Some(Self::VaH264Lp) => info!("using vah264lpenc (gst-plugin-va hardware encoding)"),
            Some(Self::X264) => info!("using x264enc"),
            Some(Self::OpenH264) => warn!(
                "no VA-API or x264 encoder found, falling back to openh264enc. Install \
                 gst-plugin-va / mesa-va-drivers for GPU encoding or gstreamer1-plugins-ugly \
                 for x264enc."
            ),
            None => {}
        }
        found
    }

    /// `bitrate` is kbit/s for `vah264enc`, `vah264lpenc` and `x264enc`, but
    /// bit/s for `openh264enc`. Getting this wrong is a 1000x error, so the
    /// conversion lives in exactly one place.
    fn bitrate_property_value(self, kbps: u32) -> u32 {
        match self {
            Self::VaH264 | Self::VaH264Lp | Self::X264 => kbps,
            Self::OpenH264 => kbps.saturating_mul(1000),
        }
    }

    /// Builds the encoder element configured for zero-reorder, low-latency streaming
    /// with intra refresh where supported.
    pub fn build(self, kbps: u32, framerate: u32) -> Result<gst::Element, gst::glib::BoolError> {
        let e = gst::ElementFactory::make(self.element_name());
        let element = match self {
            Self::VaH264 | Self::VaH264Lp => {
                let element = e.build()?;
                let Some(rc_mode) = va_rate_control_nick(&element) else {
                    return Err(gst::glib::bool_error!(
                        "{} does not support CBR or VBR rate control",
                        self.element_name()
                    ));
                };
                element.set_property_from_str("rate-control", rc_mode);
                element.set_property("bitrate", self.bitrate_property_value(kbps));

                // Tight ~0.5s CPB prevents sudden multi-megabit bursts that can
                // overflow the tablet's input queue on scene transitions.
                set_uint_clamped(&element, "cpb-size", (kbps / 2).max(1000));

                // Zero reorder buffering: no B-frames and a single forward
                // reference frame.
                set_uint_clamped(&element, "b-frames", 0);
                set_uint_clamped(&element, "ref-frames", 1);

                // Fast hardware speed/latency preset (1 = slowest, 7 = fastest).
                set_uint_clamped(&element, "target-usage", 6);

                // Multi-slice + macroblock-level bitrate control spreads intra
                // refresh blocks smoothly and enables parallel slice decode.
                set_uint_clamped(&element, "num-slices", 4);
                set_enum_if_present(&element, "mbbrc", &["enabled", "on"]);

                // Rolling intra refresh if exposed by this GStreamer `va` build;
                // otherwise smooth intra insertion within a steady GOP backed by RFI.
                let has_rolling_ir = set_enum_if_present(
                    &element,
                    "intra-refresh-mode",
                    &["row", "vertical", "column", "horizontal", "adaptive"],
                );
                let gop = if has_rolling_ir {
                    intra_refresh_interval_frames(framerate)
                } else {
                    steady_gop_frames(framerate)
                };
                set_uint_clamped(&element, "key-int-max", gop);
                if !has_rolling_ir {
                    // Insert lightweight non-IDR intra refresh frames inside the GOP
                    // while RFI supplies true IDRs on packet/frame loss.
                    set_uint_clamped(&element, "i-frames", 2);
                }
                element
            }
            Self::X264 => e
                .property("bitrate", self.bitrate_property_value(kbps))
                .property_from_str("tune", "zerolatency")
                .property_from_str("speed-preset", "ultrafast")
                .property_from_str("byte-stream", "true")
                // Zero reorder buffer + rolling Periodic Intra Refresh (PIR):
                // eliminates periodic IDR size spikes while GstForceKeyUnit (RFI)
                // still emits an immediate IDR with SPS/PPS on demand.
                .property("bframes", 0u32)
                .property("ref", 1u32)
                .property("intra-refresh", true)
                .property("vbv-buf-capacity", 300u32)
                .property("key-int-max", intra_refresh_interval_frames(framerate))
                .build()?,
            Self::OpenH264 => {
                let element = e
                    .property("bitrate", self.bitrate_property_value(kbps))
                    .property_from_str("rate-control", "bitrate")
                    .property_from_str("complexity", "low")
                    .property("gop-size", steady_gop_frames(framerate))
                    .build()?;
                set_enum_if_present(&element, "usage-type", &["screen"]);
                set_enum_if_present(&element, "slice-mode", &["auto"]);
                set_uint_clamped(&element, "multi-thread", 4);
                element
            }
        };
        debug!(
            encoder = self.element_name(),
            kbps, framerate, "encoder built"
        );
        Ok(element)
    }

    /// Changes bitrate on a running pipeline. All supported encoders accept this
    /// in PLAYING state, which is what makes adaptive control possible.
    pub fn set_bitrate(self, element: &gst::Element, kbps: u32) {
        element.set_property("bitrate", self.bitrate_property_value(kbps));
        if self.is_va() {
            set_uint_clamped(element, "cpb-size", (kbps / 2).max(1000));
        }
    }
}

/// Sets a `u32` GObject property clamped to the element's declared `[min, max]`
/// range, doing nothing if the driver did not register the property.
fn set_uint_clamped(element: &gst::Element, name: &str, desired: u32) -> bool {
    let Some(pspec) = element.find_property(name) else {
        return false;
    };
    if let Ok(uint_spec) = pspec.downcast::<gst::glib::ParamSpecUInt>() {
        let clamped = desired.clamp(uint_spec.minimum(), uint_spec.maximum());
        element.set_property(name, clamped);
        return true;
    }
    false
}

/// Sets an enum property to the first matching candidate nick supported by the
/// element's runtime `GEnum`, returning `true` when a match was applied.
fn set_enum_if_present(element: &gst::Element, name: &str, candidates: &[&str]) -> bool {
    let Some(pspec) = element.find_property(name) else {
        return false;
    };
    let Some(enum_class) = gst::glib::EnumClass::with_type(pspec.value_type()) else {
        return false;
    };
    for &nick in candidates {
        if enum_class.value_by_nick(nick).is_some() {
            element.set_property_from_str(name, nick);
            return true;
        }
    }
    false
}

/// Picks `"cbr"` (preferred) or `"vbr"` from a VA encoder's dynamically-generated
/// `rate-control` enum, without panicking if a driver omits either mode.
fn va_rate_control_nick(element: &gst::Element) -> Option<&'static str> {
    let pspec = element.find_property("rate-control")?;
    let enum_class = gst::glib::EnumClass::with_type(pspec.value_type())?;
    if enum_class.value_by_nick("cbr").is_some() {
        Some("cbr")
    } else if enum_class.value_by_nick("vbr").is_some() {
        Some("vbr")
    } else {
        None
    }
}

fn steady_gop_frames(nominal_framerate: u32) -> u32 {
    nominal_framerate
        .saturating_mul(3)
        .clamp(24, STEADY_GOP_FRAMES)
}

fn intra_refresh_interval_frames(nominal_framerate: u32) -> u32 {
    nominal_framerate.clamp(12, INTRA_REFRESH_WAVE_FRAMES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_units_differ_between_encoders() {
        assert_eq!(Encoder::VaH264.bitrate_property_value(15_000), 15_000);
        assert_eq!(Encoder::VaH264Lp.bitrate_property_value(15_000), 15_000);
        assert_eq!(Encoder::X264.bitrate_property_value(15_000), 15_000);
        assert_eq!(Encoder::OpenH264.bitrate_property_value(15_000), 15_000_000);
    }

    #[test]
    fn bitrate_conversion_cannot_overflow() {
        assert_eq!(Encoder::OpenH264.bitrate_property_value(u32::MAX), u32::MAX);
    }

    #[test]
    fn va_hardware_encoders_are_preferred_over_software() {
        assert_eq!(Encoder::PREFERENCE[0], Encoder::VaH264);
        assert_eq!(Encoder::PREFERENCE[1], Encoder::VaH264Lp);
        assert_eq!(Encoder::PREFERENCE[2], Encoder::X264);
        assert_eq!(Encoder::PREFERENCE[3], Encoder::OpenH264);
    }

    #[test]
    fn input_pixel_formats_match_encoder_capabilities() {
        assert_eq!(Encoder::VaH264.input_format(), "NV12");
        assert_eq!(Encoder::VaH264Lp.input_format(), "NV12");
        assert_eq!(Encoder::X264.input_format(), "I420");
        assert_eq!(Encoder::OpenH264.input_format(), "I420");
    }

    #[test]
    fn gop_and_intra_refresh_intervals_are_bounded() {
        for fps in [0, 1, 10, 30, 60, 240] {
            assert!(steady_gop_frames(fps) >= 24);
            assert!(intra_refresh_interval_frames(fps) >= 12);
        }
    }
}
