use std::collections::HashMap;
use std::time::Duration;

use egui::Id;

/// Critically-damped / spring-interpolated scalar for tactile UI motion (tabs, toggles, pills).
#[derive(Debug, Clone, Copy)]
pub struct Spring {
    pub value: f32,
    pub velocity: f32,
    pub target: f32,
    pub stiffness: f32,
    pub damping: f32,
}

impl Spring {
    pub fn new(initial: f32, stiffness: f32, damping: f32) -> Self {
        Self {
            value: initial,
            velocity: 0.0,
            target: initial,
            stiffness,
            damping,
        }
    }

    /// Advances the spring by `dt` seconds. Returns `true` if still in motion.
    pub fn step(&mut self, dt: f32) -> bool {
        let dt = dt.clamp(0.001, 0.05);
        // Substep if dt is large to keep spring unconditionally stable.
        let steps = if dt > 0.02 { 2 } else { 1 };
        let h = dt / steps as f32;

        for _ in 0..steps {
            let displacement = self.value - self.target;
            let accel = -self.stiffness * displacement - self.damping * self.velocity;
            self.velocity += accel * h;
            self.value += self.velocity * h;
        }

        if (self.value - self.target).abs() < 0.0012 && self.velocity.abs() < 0.004 {
            self.value = self.target;
            self.velocity = 0.0;
            false
        } else {
            true
        }
    }
}

/// Frame-rate independent exponential smoothing scalar (`1 - e^(-speed * dt)`).
#[derive(Debug, Clone, Copy)]
pub struct SmoothVal {
    pub value: f32,
    pub target: f32,
    pub speed: f32,
}

impl SmoothVal {
    pub fn new(initial: f32, speed: f32) -> Self {
        Self {
            value: initial,
            target: initial,
            speed,
        }
    }

    /// Advances toward `target`. Returns `true` while visibly moving.
    pub fn step(&mut self, dt: f32) -> bool {
        let dt = dt.clamp(0.001, 0.05);
        let alpha = 1.0 - (-self.speed * dt).exp();
        self.value += (self.target - self.value) * alpha;
        if (self.value - self.target).abs() < 0.0015 {
            self.value = self.target;
            false
        } else {
            true
        }
    }
}

/// Silky liquid continuous VU bar physics: fast exponential attack, smooth decay,
/// plus a tiny floating peak dot with brief hold and gentle gravity falloff.
#[derive(Debug, Clone, Copy, Default)]
pub struct LiquidVuState {
    pub level: f32,
    pub peak: f32,
    peak_hold_secs: f32,
}

impl LiquidVuState {
    /// Updates VU state for this frame. Returns `true` if the meter is visibly alive/moving.
    pub fn update(&mut self, raw_level: f32, active: bool, dt: f32) -> bool {
        let dt = dt.clamp(0.001, 0.05);
        let target = if active {
            raw_level.clamp(0.0, 1.0).powf(0.65)
        } else {
            0.0
        };

        // Fast attack (~28/s), silky decay (~9/s)
        let speed = if target >= self.level { 28.0 } else { 9.5 };
        let alpha = 1.0 - (-speed * dt).exp();
        self.level += (target - self.level) * alpha;
        if self.level < 0.002 && target < 0.002 {
            self.level = 0.0;
        }

        // Floating peak dot with 0.42s hold and smooth falloff
        if self.level >= self.peak {
            self.peak = self.level;
            self.peak_hold_secs = 0.42;
        } else if self.peak_hold_secs > 0.0 {
            self.peak_hold_secs = (self.peak_hold_secs - dt).max(0.0);
        } else {
            let decay = 1.0 - (-6.5 * dt).exp();
            self.peak += (self.level - self.peak) * decay;
            if self.peak < 0.003 && self.level == 0.0 {
                self.peak = 0.0;
            }
        }

        self.level > 0.002 || self.peak > 0.003 || target > 0.002
    }
}

/// Centralized frame animation coordinator driving silky 60fps motion and idle 100ms settling.
#[derive(Default)]
pub struct AnimEngine {
    springs: HashMap<Id, Spring>,
    smooths: HashMap<Id, SmoothVal>,
    dt: f32,
    any_active: bool,
}

impl AnimEngine {
    pub fn begin_frame(&mut self, ctx: &egui::Context) {
        self.dt = ctx.input(|i| i.stable_dt.clamp(0.001, 0.05));
        self.any_active = false;
    }

    pub fn dt(&self) -> f32 {
        self.dt
    }

    pub fn mark_active(&mut self) {
        self.any_active = true;
    }

    /// Drives a critically-damped spring toward `target` (`stiffness=340, damping=36` ≈ crisp Apple snap).
    pub fn spring(&mut self, id: Id, target: f32, stiffness: f32, damping: f32) -> f32 {
        let entry = self
            .springs
            .entry(id)
            .or_insert_with(|| Spring::new(target, stiffness, damping));
        entry.target = target;
        entry.stiffness = stiffness;
        entry.damping = damping;
        if entry.step(self.dt) {
            self.any_active = true;
        }
        entry.value
    }

    /// Drives an exponential smoother toward `target`.
    pub fn smooth(&mut self, id: Id, target: f32, speed: f32) -> f32 {
        let entry = self
            .smooths
            .entry(id)
            .or_insert_with(|| SmoothVal::new(target, speed));
        entry.target = target;
        entry.speed = speed;
        if entry.step(self.dt) {
            self.any_active = true;
        }
        entry.value
    }

    /// Immediately resets a smooth channel's current value (e.g. tab entrance fade from 0.0 -> 1.0).
    pub fn reset_smooth(&mut self, id: Id, value: f32, speed: f32) {
        self.smooths.insert(id, SmoothVal::new(value, speed));
        self.any_active = true;
    }

    /// Schedules 16ms (~60fps) repaint while active, or settles quietly to 100ms when idle.
    pub fn schedule_repaint(&self, ctx: &egui::Context) {
        let interval = if self.any_active {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(100)
        };
        ctx.request_repaint_after(interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_converges_cleanly_to_target() {
        let mut s = Spring::new(0.0, 360.0, 38.0);
        s.target = 1.0;
        let mut moving = true;
        for _ in 0..120 {
            moving = s.step(1.0 / 60.0);
            if !moving {
                break;
            }
        }
        assert!(!moving);
        assert!((s.value - 1.0).abs() < 0.002);
    }

    #[test]
    fn smooth_val_converges_exponentially() {
        let mut v = SmoothVal::new(0.0, 16.0);
        v.target = 1.0;
        let mut steps = 0;
        while v.step(1.0 / 60.0) && steps < 120 {
            steps += 1;
        }
        assert!(steps < 120);
        assert!((v.value - 1.0).abs() < 0.002);
    }

    #[test]
    fn liquid_vu_rises_fast_holds_peak_and_settles_to_zero() {
        let mut vu = LiquidVuState::default();
        for _ in 0..8 {
            vu.update(0.85, true, 1.0 / 60.0);
        }
        assert!(vu.level > 0.75);
        assert!(vu.peak >= vu.level);

        // Peak stays held briefly after signal drops
        vu.update(0.0, true, 1.0 / 60.0);
        assert!(vu.peak > vu.level);

        // Eventually settles fully to 0 and reports inactive
        let mut alive = true;
        for _ in 0..180 {
            alive = vu.update(0.0, true, 1.0 / 60.0);
        }
        assert!(!alive);
        assert_eq!(vu.level, 0.0);
        assert_eq!(vu.peak, 0.0);
    }
}
