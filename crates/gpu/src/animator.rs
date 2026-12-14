//! Slide animation state machine.
//!
//! Tracks a single directional gallery slide (Next / Previous) and its
//! eased progress in [0, 1]. The viewer uses the progress to place the
//! incoming and outgoing images.
//!
//! The curve is ease-in-out-cubic: velocity is zero at both ends, so the
//! motion picks up after a short beat and lands softly. (An ease-out variant —
//! peak velocity at t=0 — was tried and rejected: because both curves have the
//! same peak velocity, it did not make repeated arrow presses feel faster, it
//! only made consecutive slides look disjointed, each one starting at full
//! speed with no settle before the next began.)

#[derive(Debug, Clone, Copy)]
pub struct AffineTransform {
    pub m11: f32, pub m12: f32,
    pub m21: f32, pub m22: f32,
    pub dx: f32,  pub dy: f32,
}

impl AffineTransform {
    pub fn identity() -> Self {
        Self { m11: 1.0, m12: 0.0, m21: 0.0, m22: 1.0, dx: 0.0, dy: 0.0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum AnimType {
    None,
    Slide,
}

pub struct Animator {
    anim_type: AnimType,
    start_time: std::time::Instant,
    duration: f32,
    /// Duration used by the next start_slide.
    slide_duration: f32,
}

impl Animator {
    pub fn new() -> Self {
        Self {
            anim_type: AnimType::None,
            start_time: std::time::Instant::now(),
            duration: 0.0,
            slide_duration: 0.35,
        }
    }

    pub fn start_slide(&mut self, dir: crate::viewer::SlideDir) {
        self.anim_type = AnimType::Slide;
        self.start_time = std::time::Instant::now();
        self.duration = self.slide_duration;
        // A direction of `None` is a direct cut, not a slide.
        if matches!(dir, crate::viewer::SlideDir::None) {
            self.anim_type = AnimType::None;
        }
    }

    pub fn reset(&mut self) {
        self.anim_type = AnimType::None;
    }

    pub fn is_sliding(&self) -> bool {
        self.anim_type == AnimType::Slide && self.progress() < 1.0
    }

    /// Alias of [`Self::is_sliding`], kept for the viewer's
    /// `is_transitioning` aggregate.
    pub fn is_animating(&self) -> bool {
        self.is_sliding()
    }

    /// Eased slide progress in [0, 1]. Returns 1.0 when not sliding so a
    /// caller can treat the animation as finished.
    pub fn slide_progress(&self) -> f32 {
        self.eased_progress()
    }

    fn progress(&self) -> f32 {
        if self.anim_type != AnimType::Slide {
            return 1.0;
        }
        let elapsed = self.start_time.elapsed().as_secs_f32();
        (elapsed / self.duration).min(1.0)
    }

    fn eased_progress(&self) -> f32 {
        let t = self.progress();
        // ease-in-out-cubic: 4t³ for t<0.5, 1 − (−2t+2)³/2 otherwise.
        // Zero velocity at both ends (soft pick-up, decelerating landing).
        if t < 0.5 {
            4.0 * t * t * t
        } else {
            1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
        }
    }
}
