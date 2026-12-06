//! Cooperative sync control shared by the CLI and the desktop shell.

use std::sync::atomic::{AtomicBool, Ordering};

use zoom_exporter_core::sync::SyncControl;

/// Pause/cancel flags checked by the exporter engine between meetings and files
/// and mirrored into the shared core upload queue. The desktop shell keeps one
/// instance in its managed state so pause/resume/cancel commands affect the
/// running sync without a second channel.
#[derive(Debug, Default)]
pub struct AtomicSyncControl {
    paused: AtomicBool,
    cancelled: AtomicBool,
}

impl AtomicSyncControl {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears both flags before a new run starts.
    pub fn reset(&self) {
        self.paused.store(false, Ordering::Relaxed);
        self.cancelled.store(false, Ordering::Relaxed);
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::Relaxed);
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

impl SyncControl for AtomicSyncControl {
    fn paused(&self) -> bool {
        self.is_paused()
    }

    fn cancelled(&self) -> bool {
        self.is_cancelled()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_resume_and_cancel_flags_are_visible_to_the_engine() {
        let control = AtomicSyncControl::new();
        assert!(!control.paused());
        assert!(!control.cancelled());
        control.pause();
        assert!(control.paused());
        control.resume();
        assert!(!control.paused());
        control.cancel();
        assert!(control.cancelled());
        control.reset();
        assert!(!control.paused());
        assert!(!control.cancelled());
    }
}
