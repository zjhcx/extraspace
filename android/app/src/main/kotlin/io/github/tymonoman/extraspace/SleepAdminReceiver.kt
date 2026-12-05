package io.github.tymonoman.extraspace

import android.app.admin.DeviceAdminReceiver

/**
 * Minimal Device Admin receiver granting `force-lock` so [MirrorActivity] can
 * put the tablet display to sleep (`DevicePolicyManager.lockNow`) immediately
 * when it receives `HOST_LOCKED` or `HOST_SUSPEND` from the desktop.
 */
class SleepAdminReceiver : DeviceAdminReceiver()
