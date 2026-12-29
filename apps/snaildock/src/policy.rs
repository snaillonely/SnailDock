//! Unified 2-Switch Update Policy (`auto_check` + `auto_apply`) & Trigger Origin Semantics.
//!
//! Per `docs/app-muxd-refactor-plan.md`:
//! - Automatic updates retain ONLY two switches: `auto_check` and `auto_apply` (`auto_apply`
//!   defaults to `false`).
//! - Foreground may discover, download, verify, and stage without stealing focus.
//! - Automatic activation/relay ONLY runs when `auto_apply` is enabled AND the app is in the
//!   background at an interactive safe-point (zero fixed 15-second waits).
//! - Explicitly user-initiated commands (CLI or Settings UI button) may proceed immediately once
//!   interactive safe-points are satisfied, and remember their user-initiated origin if deferred
//!   at `WaitingSafe`.

use snaildock_domain::{Settings, UpdatePhase, UpdatePolicyDto};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerOrigin {
    /// Explicitly requested by the user via CLI (`update apply` / `import-local` / `retry`) or UI button.
    UserExplicit,
    /// Triggered automatically by the periodic background scheduler.
    AutomaticScheduler,
}

impl TriggerOrigin {
    pub fn is_automatic(self) -> bool {
        matches!(self, Self::AutomaticScheduler)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppUpdatePolicy {
    pub auto_check: bool,
    pub auto_apply: bool,
    pub check_interval_secs: u64,
}

impl Default for AppUpdatePolicy {
    fn default() -> Self {
        Self {
            auto_check: true,
            auto_apply: false,
            check_interval_secs: 6 * 3600,
        }
    }
}

impl AppUpdatePolicy {
    pub fn from_settings(settings: &Settings, recovery_blocked: bool) -> Self {
        if recovery_blocked {
            return Self {
                auto_check: false,
                auto_apply: false,
                check_interval_secs: 6 * 3600,
            };
        }
        let auto_check = settings.auto_check_updates;
        let auto_apply = auto_check && settings.auto_install_updates;
        Self {
            auto_check,
            auto_apply,
            check_interval_secs: 6 * 3600,
        }
    }

    pub fn apply_dto(&mut self, dto: &UpdatePolicyDto) {
        self.auto_check = dto.auto_check;
        self.auto_apply = dto.auto_check && dto.auto_install;
        if dto.check_interval_secs >= 60 {
            self.check_interval_secs = dto.check_interval_secs;
        }
    }

    /// Return true when the background scheduler is permitted to resume a `WaitingSafe` attempt.
    /// - A user-initiated attempt that paused at `WaitingSafe` (e.g. during an active mouse drag or
    ///   IME composition) resumes automatically as soon as the interactive safe-point clears!
    /// - An automatic scheduler attempt ONLY activates when `auto_apply` is enabled AND the app is
    ///   currently in the background (`!app_active`).
    pub fn can_scheduler_resume_waiting_safe(
        &self,
        waiting_was_user_explicit: bool,
        app_active: bool,
    ) -> bool {
        if waiting_was_user_explicit {
            true
        } else {
            self.auto_apply && !app_active
        }
    }

    /// Return true when the periodic scheduler may automatically apply a newly discovered/staged
    /// candidate (`auto_apply` enabled AND app is in the background so focus is never stolen).
    pub fn can_scheduler_auto_apply(&self, app_active: bool) -> bool {
        self.auto_apply && !app_active
    }
}

/// Return true if an active operation in `phase` is still before the irreversible activation/commit
/// boundary and can therefore be cancelled safely.
pub fn is_cancellable_phase(phase: UpdatePhase) -> bool {
    matches!(
        phase,
        UpdatePhase::Checking
            | UpdatePhase::Downloading
            | UpdatePhase::Verifying
            | UpdatePhase::Staging
            | UpdatePhase::Preparing
    )
}
