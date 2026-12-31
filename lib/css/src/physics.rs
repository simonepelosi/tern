//! Shared analytic motion math for CSS timing, retained-node following and
//! gesture release. Unit mass, seconds and a single spring convention.

use stencil_math::DVec2;

/// A damped spring's constants: stiffness `k` and damping `c` (unit mass).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpringParams {
	/// Stiffness.
	pub k: f64,
	/// Damping.
	pub c: f64,
}

impl SpringParams {
	/// Natural period in seconds and damping ratio: k=(2π/response)²,
	/// c=4πζ/response. Parameters must be finite and physically representable.
	pub fn from_response(response: f64, zeta: f64) -> Self {
		assert!(response.is_finite() && response > 0.0, "response must be positive and finite");
		assert!(zeta.is_finite() && zeta >= 0.0, "damping must be nonnegative and finite");
		let w = std::f64::consts::TAU / response;
		let params = Self { k: w * w, c: 2.0 * zeta * w };
		assert!(
			params.k.is_finite() && params.k > 0.0 && params.c.is_finite(),
			"spring constants must be representable"
		);
		params
	}

	/// Modern `SwiftUI` duration/bounce mapping, duration in seconds. For
	/// `0 <= bounce < 1`, ζ=1-bounce; for `-1 < bounce < 0`, ζ=1/(1+bounce).
	/// Duration is perceptual, not physical settling time. Undamped bounce=1
	/// is excluded because it cannot deliver settling completion.
	pub fn from_duration(duration: f64, bounce: f64) -> Self {
		assert!(bounce.is_finite() && bounce > -1.0 && bounce < 1.0, "bounce must be in (-1, 1)");
		let zeta = if bounce < 0.0 {
			1.0 / (1.0 + bounce)
		} else {
			1.0 - bounce
		};
		Self::from_response(duration, zeta)
	}

	/// Position and velocity `t` seconds after `(x0,v0)`, targeting zero.
	pub fn eval(self, x0: f64, v0: f64, t: f64) -> (f64, f64) {
		let w0 = self.k.sqrt();
		let zeta = self.c / (2.0 * w0);
		if (zeta - 1.0).abs() < 1e-6 {
			let (a, b) = (x0, v0 + w0 * x0);
			let e = (-w0 * t).exp();
			return ((a + b * t) * e, (b - w0 * (a + b * t)) * e);
		}
		if zeta < 1.0 {
			let wd = w0 * (1.0 - zeta * zeta).sqrt();
			let (a, b) = (x0, (v0 + zeta * w0 * x0) / wd);
			let e = (-zeta * w0 * t).exp();
			let (s, c) = (wd * t).sin_cos();
			let x = e * (a * c + b * s);
			let v = e * ((b * wd - zeta * w0 * a) * c - (a * wd + zeta * w0 * b) * s);
			return (x, v);
		}
		// Rationalize the slow overdamped root, avoiding cancellation for
		// negative bounce close to -1.
		let sum = zeta + (zeta * zeta - 1.0).sqrt();
		let (r1, r2) = (-w0 / sum, -w0 * sum);
		let b = (v0 - r1 * x0) / (r2 - r1);
		let a = x0 - b;
		let (e1, e2) = ((r1 * t).exp(), (r2 * t).exp());
		(a * e1 + b * e2, a * r1 * e1 + b * r2 * e2)
	}

	/// Seconds until a spring let go at `(x0,v0)` rests: from then on it stays
	/// within `within` of zero and slower than `speed` per second. Mechanical
	/// energy bounds both, so a crossing of the target is never mistaken for
	/// rest. Rounded up to a 120 Hz frame; the spring must be damped.
	pub fn rest_time(self, x0: f64, v0: f64, within: f64, speed: f64) -> f64 {
		assert!(self.k.is_finite() && self.k > 0.0);
		assert!(self.c.is_finite() && self.c > 0.0);
		assert!(x0.is_finite() && v0.is_finite());
		let most = (self.k * within.powi(2)).min(speed.powi(2));
		let rest = |t| {
			let (x, v) = self.eval(x0, v0, t);
			v * v + self.k * x.powi(2) <= most
		};
		if rest(0.0) {
			return 0.0;
		}
		let mut hi = std::f64::consts::TAU / self.k.sqrt();
		while !rest(hi) {
			hi *= 2.0;
		}
		let mut lo = 0.0;
		for _ in 0..32 {
			let mid = f64::midpoint(lo, hi);
			if rest(mid) {
				hi = mid;
			} else {
				lo = mid;
			}
		}
		(hi * 120.0).ceil() / 120.0
	}

	/// Gesture keyframe settling: half a pixel and 10 px/s, capped at 2s.
	/// The normalized choreography API uses a stricter energy bound instead.
	pub fn settle_time(self, x0: f64, v0: f64, hz: f64) -> f64 {
		let dt = 1.0 / hz;
		let mut step = 0.0_f64;
		loop {
			let t = step * dt;
			if t >= 2.0 {
				return t;
			}
			let (x, v) = self.eval(x0, v0, t);
			if t > 0.05 && x.abs() < 0.5 && v.abs() < 10.0 {
				return t;
			}
			step += 1.0;
		}
	}
}

/// Second-order follow parameters, shared by CSS and imperative adapters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FollowParams {
	/// Natural frequency in Hz.
	pub frequency: f64,
	/// Damping ratio ζ, nonnegative (zero is an undamped follower).
	pub damping:   f64,
	/// Feed-forward response r: zero lags, negative values anticipate.
	pub response:  f64,
}

impl FollowParams {
	/// Panics for nonfinite parameters, nonpositive frequency or negative
	/// damping.
	pub fn new(frequency: f64, damping: f64, response: f64) -> Self {
		assert!(frequency.is_finite() && frequency > 0.0);
		assert!(damping.is_finite() && damping >= 0.0);
		assert!(response.is_finite());
		Self { frequency, damping, response }
	}
}

impl Default for FollowParams {
	/// Community Pow-style tuning, not a universal Apple control preset.
	fn default() -> Self {
		Self::new(3.0, 0.85, -0.2)
	}
}

/// Two-axis state for `y'' + 2ζω y' + ω²y = ω²x + rζω x'`.
/// Retargeting never resets position or velocity. Integration is analytic
/// for piecewise-linear input, stable even across a long document frame.
#[derive(Clone, Copy, Debug)]
pub struct FollowState {
	/// Position in CSS px.
	pub position:     DVec2,
	/// Velocity in CSS px/s.
	pub velocity:     DVec2,
	/// Acceleration in CSS px/s².
	pub acceleration: DVec2,
	params:           FollowParams,
	physical:         SpringParams,
}

impl FollowState {
	/// Starts at rest.
	pub fn new(params: FollowParams, position: DVec2) -> Self {
		let params = FollowParams::new(params.frequency, params.damping, params.response);
		assert!(position.is_finite());
		Self {
			position,
			velocity: DVec2::ZERO,
			acceleration: DVec2::ZERO,
			params,
			physical: SpringParams::from_response(1.0 / params.frequency, params.damping),
		}
	}

	/// Changes tuning without resetting retained position or velocity.
	pub fn retune(&mut self, params: FollowParams) {
		if self.params != params {
			let params = FollowParams::new(params.frequency, params.damping, params.response);
			self.physical = SpringParams::from_response(1.0 / params.frequency, params.damping);
			self.params = params;
		}
	}

	/// Adopts a target instantly, clearing all residual motion/deformation.
	pub const fn snap(&mut self, target: DVec2) {
		self.position = target;
		self.velocity = DVec2::ZERO;
		self.acceleration = DVec2::ZERO;
	}

	/// Advances a linearly moving input ending at target after `dt` seconds.
	/// Invalid input or nonpositive dt leaves all retained state unchanged.
	pub fn advance(&mut self, target: DVec2, velocity: DVec2, dt: f64) {
		if !dt.is_finite() || dt <= 0.0 || !(target.is_finite() && velocity.is_finite()) {
			return;
		}
		let w = std::f64::consts::TAU * self.params.frequency;
		let lag = self.params.damping * (self.params.response - 2.0) / w;
		let end = target + velocity * lag;
		let start = end - velocity * dt;
		let (x0, v0) =
			self
				.physical
				.eval(self.position.x - start.x, self.velocity.x - velocity.x, dt);
		let (x1, v1) =
			self
				.physical
				.eval(self.position.y - start.y, self.velocity.y - velocity.y, dt);
		let position = end + DVec2::new(x0, x1);
		let velocity = velocity + DVec2::new(v0, v1);
		self.position = position;
		self.velocity = velocity;
		self.acceleration = (target - position) * self.physical.k
			+ velocity * (self.params.response * self.params.damping * w)
			- velocity * self.physical.c;
	}

	/// Whether mechanical energy bounds future displacement to .0015px and
	/// speed to .02px/s once the target stops moving.
	pub fn is_settled(&self, target: DVec2) -> bool {
		let delta = self.position - target;
		let energy = self.velocity * self.velocity + delta * delta * self.physical.k;
		energy.max_element() <= (self.physical.k * 0.0015_f64.powi(2)).min(0.02_f64.powi(2))
	}

	/// Bounded acceleration squash; max fraction is clamped to [0,.15].
	/// Gain is seconds²/px; zero deformation at rest.
	pub fn scale(&self, gain: f64, max_fraction: f64) -> DVec2 {
		let limit = max_fraction.clamp(0.0, 0.15);
		let s = ((self.acceleration.y - self.acceleration.x) * gain).clamp(-limit, limit);
		DVec2::new(1.0 + s, 1.0 - s)
	}
}
