use std::time::Instant;

/// Angular frequency (rad/s) for critically damped spring collapse (snappy ~170ms visual exit).
const OMEGA_HIDE: f32 = 34.0;
/// Angular frequency (rad/s) for critically damped spring reveal (smooth ~220ms visual entry).
const OMEGA_SHOW: f32 = 26.0;
/// Sub-pixel position threshold below which the transition snaps cleanly to its target.
const SETTLE_EPS_PX: f32 = 0.4;
/// Velocity threshold (px/s) below which the transition is considered at rest.
const SETTLE_EPS_VEL: f32 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SidebarTransitionStep {
    pub width: f32,
    pub active: bool,
    pub just_settled: bool,
}

/// Presentation-layer state for the sidebar Split-View Collapse Transition.
///
/// Decouples transient visual width (driven by `Window::request_animation_frame` and a
/// critically damped spring) from the model boolean `sidebar_hidden`.
#[derive(Debug, Clone, Default)]
pub struct SidebarTransition {
    width: f32,
    velocity: f32,
    target: f32,
    active: bool,
    last_step_at: Option<Instant>,
    initialized: bool,
}

impl SidebarTransition {
    pub fn uninitialized() -> Self {
        Self::default()
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn width(&self, fallback: f32) -> f32 {
        if self.initialized {
            self.width
        } else {
            fallback.max(0.0)
        }
    }

    /// Whether the inner sidebar subtree should remain mounted for rendering.
    /// Keeps the sidebar alive while collapsing until the presentation width settles at zero.
    pub fn should_render_sidebar(&self, model_hidden: bool) -> bool {
        if !self.initialized {
            return !model_hidden;
        }
        !model_hidden || (self.active && self.width > SETTLE_EPS_PX)
    }

    /// Snap immediately to `width`, cancelling any in-flight spring motion.
    pub fn snap_to(&mut self, width: f32) {
        let w = width.max(0.0);
        self.width = w;
        self.target = w;
        self.velocity = 0.0;
        self.active = false;
        self.last_step_at = None;
        self.initialized = true;
    }

    /// Retarget the transition toward `target_width`, preserving current position and velocity
    /// when interrupting an in-flight animation.
    pub fn retarget(
        &mut self,
        current_fallback_width: f32,
        target_width: f32,
        expanded_width: f32,
        reduced_motion: bool,
        now: Instant,
    ) {
        if !self.initialized {
            self.width = current_fallback_width.max(0.0);
            self.target = self.width;
            self.initialized = true;
        } else if self.active {
            let max_w = expanded_width.max(self.target).max(self.width);
            self.integrate_to(self.target, max_w, now);
        }

        let target = target_width.max(0.0);
        if reduced_motion
            || ((self.width - target).abs() <= SETTLE_EPS_PX
                && self.velocity.abs() <= SETTLE_EPS_VEL)
        {
            self.snap_to(target);
            return;
        }

        self.target = target;
        self.active = true;
        self.last_step_at = Some(now);
    }

    /// Advance the presentation width to `now`, dynamically tracking `target_width` (e.g. if the
    /// window itself resizes while an animation is in flight).
    pub fn step(
        &mut self,
        target_width: f32,
        expanded_width: f32,
        reduced_motion: bool,
        now: Instant,
    ) -> SidebarTransitionStep {
        let target = target_width.max(0.0);
        if !self.initialized {
            self.snap_to(target);
            return SidebarTransitionStep {
                width: self.width,
                active: false,
                just_settled: false,
            };
        }

        if !self.active {
            self.width = target;
            self.target = target;
            self.velocity = 0.0;
            self.last_step_at = None;
            return SidebarTransitionStep {
                width: self.width,
                active: false,
                just_settled: false,
            };
        }

        if reduced_motion {
            self.snap_to(target);
            return SidebarTransitionStep {
                width: self.width,
                active: false,
                just_settled: true,
            };
        }

        self.target = target;
        let max_w = expanded_width.max(target);
        self.integrate_to(target, max_w, now);

        if (self.width - self.target).abs() <= SETTLE_EPS_PX
            && self.velocity.abs() <= SETTLE_EPS_VEL
        {
            self.snap_to(self.target);
            return SidebarTransitionStep {
                width: self.width,
                active: false,
                just_settled: true,
            };
        }

        SidebarTransitionStep {
            width: self.width,
            active: true,
            just_settled: false,
        }
    }

    /// Horizontal offset for the fixed-width inner sidebar inside the clipping wrapper so its
    /// right divider tracks the expanding/shrinking stage seamlessly.
    pub fn slide_offset_x(&self, expanded_width: f32) -> f32 {
        (self.width - expanded_width.max(0.0)).min(0.0)
    }

    /// Subtle visual opacity easing while sliding in/out; strictly `1.0` when settled.
    pub fn visual_opacity(&self, expanded_width: f32) -> f32 {
        if !self.active {
            return 1.0;
        }
        let frac = (self.width / expanded_width.max(1.0)).clamp(0.0, 1.0);
        0.25 + 0.75 * frac.sqrt()
    }

    fn integrate_to(&mut self, target: f32, max_w: f32, now: Instant) {
        let dt = self
            .last_step_at
            .map_or(0.0, |prev| now.saturating_duration_since(prev).as_secs_f32());
        self.last_step_at = Some(now);
        if dt <= 0.0 {
            return;
        }

        let omega = if target <= SETTLE_EPS_PX {
            OMEGA_HIDE
        } else {
            OMEGA_SHOW
        };

        // Closed-form critically damped spring (zeta = 1.0): unconditionally stable for any dt >= 0.
        let x0 = self.width - target;
        let v0 = self.velocity;
        let decay = (-omega * dt).exp();
        let b = v0 + omega * x0;
        let next_x = (x0 + b * dt) * decay;
        let next_v = (v0 - omega * b * dt) * decay;

        let mut next_w = target + next_x;
        let mut clamped_v = next_v;
        if next_w < 0.0 {
            next_w = 0.0;
            clamped_v = clamped_v.max(0.0);
        } else if next_w > max_w {
            next_w = max_w;
            clamped_v = clamped_v.min(0.0);
        }

        self.width = next_w;
        self.velocity = clamped_v;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn cold_start_syncs_without_animating() {
        let mut tr = SidebarTransition::uninitialized();
        let t0 = Instant::now();
        let st = tr.step(258.0, 258.0, false, t0);
        assert_eq!(st.width, 258.0);
        assert!(!st.active);
        assert!(!st.just_settled);
        assert!(tr.should_render_sidebar(false));
    }

    #[test]
    fn collapse_and_expand_are_monotonic_and_asymmetric() {
        let t0 = Instant::now();
        let mut tr = SidebarTransition::uninitialized();
        tr.snap_to(258.0);

        // Collapse: 258 -> 0
        tr.retarget(258.0, 0.0, 258.0, false, t0);
        assert!(tr.is_active());
        assert!(tr.should_render_sidebar(true));

        let mut prev = 258.0;
        let mut hide_settle_ms = None;
        for step_ix in 1..=60 {
            let t = t0 + ms(step_ix * 8);
            let out = tr.step(0.0, 258.0, false, t);
            assert!(out.width >= 0.0 && out.width <= prev + 1e-4);
            prev = out.width;
            if out.just_settled {
                hide_settle_ms = Some(step_ix * 8);
                break;
            }
        }
        let hide_ms = hide_settle_ms.expect("collapse should settle cleanly");
        assert!(hide_ms <= 300, "collapse took {hide_ms}ms");
        assert_eq!(tr.width(258.0), 0.0);
        assert!(!tr.should_render_sidebar(true));
        assert_eq!(tr.visual_opacity(258.0), 1.0);

        // Expand: 0 -> 258
        let t1 = t0 + ms(hide_ms + 50);
        tr.retarget(0.0, 258.0, 258.0, false, t1);
        let mut prev = 0.0;
        let mut show_settle_ms = None;
        for step_ix in 1..=80 {
            let t = t1 + ms(step_ix * 8);
            let out = tr.step(258.0, 258.0, false, t);
            assert!(out.width >= prev - 1e-4 && out.width <= 258.0);
            prev = out.width;
            if out.just_settled {
                show_settle_ms = Some(step_ix * 8);
                break;
            }
        }
        let show_ms = show_settle_ms.expect("expand should settle cleanly");
        assert!(
            show_ms > hide_ms,
            "show ({show_ms}ms) should be smoother/longer than hide ({hide_ms}ms)"
        );
        assert_eq!(tr.width(0.0), 258.0);
        assert_eq!(tr.slide_offset_x(258.0), 0.0);
    }

    #[test]
    fn mid_flight_retarget_is_continuous_and_bounded() {
        let t0 = Instant::now();
        let mut tr = SidebarTransition::uninitialized();
        tr.snap_to(280.0);

        // Begin hiding, run for 64ms (~halfway).
        tr.retarget(280.0, 0.0, 280.0, false, t0);
        let mid = tr.step(0.0, 280.0, false, t0 + ms(64));
        assert!(mid.active);
        assert!(mid.width > 20.0 && mid.width < 240.0);

        // Interrupt and reverse back toward 280.0 at t0 + 72ms.
        let before_rev = tr.width(0.0);
        tr.retarget(before_rev, 280.0, 280.0, false, t0 + ms(72));
        let after_rev = tr.width(0.0);
        assert!(
            (after_rev - before_rev).abs() < 40.0,
            "retarget should advance smoothly without jumping to 0 or 280"
        );

        let mut settled = false;
        for step_ix in 1..=80 {
            let out = tr.step(280.0, 280.0, false, t0 + ms(72 + step_ix * 8));
            assert!(out.width >= 0.0 && out.width <= 280.0);
            if out.just_settled {
                settled = true;
                break;
            }
        }
        assert!(settled);
        assert_eq!(tr.width(0.0), 280.0);
    }

    #[test]
    fn compact_rail_and_reduced_motion_and_large_stall_dt() {
        let t0 = Instant::now();
        let mut tr = SidebarTransition::uninitialized();
        tr.snap_to(56.0);

        // Reduced motion snaps immediately on retarget.
        tr.retarget(56.0, 0.0, 56.0, true, t0);
        assert!(!tr.is_active());
        assert_eq!(tr.width(56.0), 0.0);

        // Normal compact rail expand, then reduced motion enabled mid-flight.
        tr.retarget(0.0, 56.0, 56.0, false, t0 + ms(10));
        assert!(tr.is_active());
        let out = tr.step(56.0, 56.0, true, t0 + ms(26));
        assert!(!out.active);
        assert!(out.just_settled);
        assert_eq!(out.width, 56.0);

        // Large stall dt (e.g. window slept for 5s) settles cleanly without NaN or blowup.
        tr.retarget(56.0, 0.0, 56.0, false, t0 + ms(50));
        let stalled = tr.step(0.0, 56.0, false, t0 + ms(5050));
        assert!(!stalled.active);
        assert!(stalled.just_settled);
        assert_eq!(stalled.width, 0.0);
    }
}
