// Stride Hill Climb Racing (com.fingersoft.hillclimb) Compatibility & Surface Compositor

use crate::graphics::{DisplayMetrics, ScreenOrientation, Surface};
use crate::gl::OpenGlEsEngine;
use crate::framework::{ActivityLifecycleState, Bundle};

#[derive(Debug, Clone)]
pub struct HcrVehicleState {
    pub position_x: f32,
    pub position_y: f32,
    pub velocity_x: f32,
    pub velocity_y: f32,
    pub wheel_angle_deg: f32,
    pub fuel_level: f32,
    pub coin_count: u32,
    pub distance_meters: f32,
}

impl Default for HcrVehicleState {
    fn default() -> Self {
        Self {
            position_x: 0.0,
            position_y: 0.0,
            velocity_x: 0.0,
            velocity_y: 0.0,
            wheel_angle_deg: 0.0,
            fuel_level: 100.0,
            coin_count: 0,
            distance_meters: 0.0,
        }
    }
}

pub struct HillClimbRacingRuntime {
    pub package_name: String,
    pub lifecycle_state: ActivityLifecycleState,
    pub display_metrics: DisplayMetrics,
    pub vehicle_state: HcrVehicleState,
    pub gl_engine: OpenGlEsEngine,
    pub surface: Surface,
    is_paused: bool,
}

impl HillClimbRacingRuntime {
    pub const TARGET_PACKAGE: &'static str = "com.fingersoft.hillclimb";
    pub const TARGET_API_LEVEL: u32 = 24; // Android 7.0+ baseline

    pub fn new(width: u32, height: u32, density: f32) -> Self {
        let metrics = DisplayMetrics {
            width_pixels: width,
            height_pixels: height,
            density,
            scaled_density: density,
            orientation: ScreenOrientation::Landscape,
        };
        Self {
            package_name: Self::TARGET_PACKAGE.to_string(),
            lifecycle_state: ActivityLifecycleState::Created,
            display_metrics: metrics.clone(),
            vehicle_state: HcrVehicleState::default(),
            gl_engine: OpenGlEsEngine::new(),
            surface: Surface::new(width, height),
            is_paused: false,
        }
    }

    pub fn on_create(&mut self, _saved_state: Option<&Bundle>) {
        self.lifecycle_state = ActivityLifecycleState::Created;
        self.gl_engine.viewport(0, 0, self.display_metrics.width_pixels as i32, self.display_metrics.height_pixels as i32);
    }

    pub fn on_resume(&mut self) {
        self.lifecycle_state = ActivityLifecycleState::Resumed;
        self.is_paused = false;
    }

    pub fn on_pause(&mut self) {
        self.lifecycle_state = ActivityLifecycleState::Paused;
        self.is_paused = true;
    }

    pub fn step_physics(&mut self, dt: f32, throttle: f32, brake: f32) {
        if self.is_paused {
            return;
        }

        // Simplified 2D Hill Climb vehicle dynamics
        let acceleration = (throttle - brake) * 12.0 - 1.5; // gravity/drag component
        self.vehicle_state.velocity_x += acceleration * dt;
        self.vehicle_state.velocity_x = self.vehicle_state.velocity_x.clamp(-30.0, 45.0);

        self.vehicle_state.position_x += self.vehicle_state.velocity_x * dt;
        self.vehicle_state.distance_meters = self.vehicle_state.position_x * 0.1;

        // Fuel consumption
        if throttle > 0.0 {
            self.vehicle_state.fuel_level = (self.vehicle_state.fuel_level - dt * 2.5).max(0.0);
        }

        // Wheel rotation proportional to velocity
        self.vehicle_state.wheel_angle_deg = (self.vehicle_state.wheel_angle_deg + self.vehicle_state.velocity_x * dt * 45.0) % 360.0;
    }

    pub fn render_frame(&mut self) -> &[u32] {
        self.gl_engine.clear_color(0.2, 0.4, 0.7, 1.0); // Sky blue background
        self.gl_engine.clear();
        self.gl_engine.draw_arrays(0, 4);
        self.gl_engine.swap_buffers(&mut self.surface)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hcr_initialization_and_lifecycle() {
        let mut hcr = HillClimbRacingRuntime::new(1920, 1080, 3.0);
        assert_eq!(hcr.package_name, "com.fingersoft.hillclimb");
        assert_eq!(hcr.lifecycle_state, ActivityLifecycleState::Created);

        hcr.on_create(None);
        hcr.on_resume();
        assert_eq!(hcr.lifecycle_state, ActivityLifecycleState::Resumed);

        hcr.step_physics(0.016, 1.0, 0.0);
        assert!(hcr.vehicle_state.position_x > 0.0);
        assert!(hcr.vehicle_state.fuel_level < 100.0);

        let fb = hcr.render_frame();
        assert_eq!(fb.len(), 1920 * 1080);

        hcr.on_pause();
        assert_eq!(hcr.lifecycle_state, ActivityLifecycleState::Paused);
    }
}
