use glam::{Mat4, Quat, Vec3};
use smithay::{
    backend::renderer::gles::GlesTexture,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Buffer as BufferCoord, Logical, Physical, Rectangle, Size},
    wayland::{
        compositor::with_states,
        shell::{
            wlr_layer::LayerSurface,
            xdg::{PopupSurface, ToplevelSurface, XdgPopupSurfaceData},
        },
    },
};

pub(crate) const REF_WIN_W: f32 = 900.0;
pub(crate) const REF_WIN_H: f32 = 650.0;
pub(crate) const QUAD_HALF_W: f32 = 0.8;
pub(crate) const QUAD_HALF_H: f32 = 0.55;
pub(crate) const FOV_Y_DEG: f32 = 45.0;

/// Exponential approach with a snap-to-target dead zone so animations
/// actually settle (invisible <0.01% jump) instead of decaying forever.
fn approach(cur: f32, target: f32, rate: f32) -> f32 {
    let next = cur + (target - cur) * rate;
    if (target - next).abs() < 1e-4 {
        target
    } else {
        next
    }
}

fn ease_out_back(x: f32) -> f32 {
    let c1 = 1.70158;
    let c3 = c1 + 1.0;
    let t = x.clamp(0.0, 1.0) - 1.0;
    1.0 + c3 * t * t * t + c1 * t * t
}

fn ease_in_back(x: f32) -> f32 {
    let c1 = 1.70158;
    let c3 = c1 + 1.0;
    let t = x.clamp(0.0, 1.0);
    c3 * t * t * t - c1 * t * t
}

pub(crate) fn dir_from_yaw_pitch(yaw: f32, pitch: f32) -> Vec3 {
    Vec3::new(
        yaw.sin() * pitch.cos(),
        pitch.sin(),
        -yaw.cos() * pitch.cos(),
    )
    .normalize()
}

pub(crate) struct Saved3DState {
    pub pos: Vec3,
    pub orientation: Quat,
    pub logical_size: (i32, i32),
}

pub(crate) struct Window3D {
    pub surface: ToplevelSurface,
    pub pos: Vec3,
    pub vel: Vec3,
    pub orientation: Quat,
    pub ang_vel: Vec3,
    pub logical_size: (f64, f64),
    pub tex_logical_size: (f64, f64),
    pub tex_origin: (f64, f64),
    pub target_scale: (f32, f32),
    pub cur_scale: (f32, f32),
    pub offscreen: Option<(Size<i32, BufferCoord>, GlesTexture)>,
    pub dirty: bool,

    // Stretch / theater fullscreen modes
    pub is_fullscreen: bool,
    pub is_stretched: bool,
    pub saved_3d: Option<Saved3DState>,
    pub fullscreen_t: f32,

    // Animation states
    pub spawn_t: f32,
    pub close_t: f32,
    pub closing: bool,
    pub focus_anim: f32,
    pub hover_anim: f32,
    pub hover_tilt: (f32, f32),
    pub target_hover_tilt: (f32, f32),
    pub drag_bank: f32,
    pub drag_pitch_vel: f32,
    pub phase: f32,

    // Overview mode: a purely visual placement (grid slot in front of the
    // camera) blended in by an underdamped spring. The window's real
    // pos/orientation/size are never touched by the overview.
    pub ov_x: f32,
    pub ov_vel: f32,
    pub ov_target: f32,
    pub ov_delay: f32,
    pub ov_pos: Vec3,
    pub ov_quat: Quat,
    pub ov_scale: (f32, f32),
    pub ov_lift_dir: Vec3,
}

impl Window3D {
    pub fn new(
        surface: ToplevelSurface,
        pos: Vec3,
        yaw: f32,
        pitch: f32,
        w: i32,
        h: i32,
        phase: f32,
    ) -> Self {
        let orientation = (Quat::from_rotation_y(-yaw) * Quat::from_rotation_x(pitch)).normalize();
        let mut win = Self {
            surface,
            pos,
            vel: Vec3::ZERO,
            orientation,
            ang_vel: Vec3::ZERO,
            logical_size: (w as f64, h as f64),
            tex_logical_size: (w as f64, h as f64),
            tex_origin: (0.0, 0.0),
            target_scale: (1.0, 1.0),
            cur_scale: (0.05, 0.05),
            offscreen: None,
            dirty: true,
            is_fullscreen: false,
            is_stretched: false,
            saved_3d: None,
            fullscreen_t: 0.0,
            spawn_t: 0.0,
            close_t: 0.0,
            closing: false,
            focus_anim: 1.0,
            hover_anim: 0.0,
            hover_tilt: (0.0, 0.0),
            target_hover_tilt: (0.0, 0.0),
            drag_bank: 0.0,
            drag_pitch_vel: 0.0,
            phase,
            ov_x: 0.0,
            ov_vel: 0.0,
            ov_target: 0.0,
            ov_delay: 0.0,
            ov_pos: pos,
            ov_quat: orientation,
            ov_scale: (1.0, 1.0),
            ov_lift_dir: -dir_from_yaw_pitch(yaw, pitch),
        };
        win.update_size(w, h);
        win.cur_scale = (win.target_scale.0 * 0.1, win.target_scale.1 * 0.1);
        win
    }

    pub fn update_size(&mut self, w: i32, h: i32) {
        if w > 0 && h > 0 {
            if self.logical_size != (w as f64, h as f64) {
                self.dirty = true;
            }
            self.logical_size = (w as f64, h as f64);
            self.target_scale = (
                (w as f32 / REF_WIN_W).clamp(0.12, 3.6),
                (h as f32 / REF_WIN_H).clamp(0.08, 3.6),
            );
        }
    }

    pub fn start_closing(&mut self) {
        if !self.closing {
            self.closing = true;
            self.close_t = 0.0;
        }
    }

    pub fn is_dead(&self) -> bool {
        self.closing && self.close_t >= 1.0
    }

    pub fn half_extents(&self) -> Vec3 {
        Vec3::new(
            (self.cur_scale.0 * QUAD_HALF_W).max(0.08),
            (self.cur_scale.1 * QUAD_HALF_H).max(0.06),
            0.09,
        )
    }

    pub fn step_physics(&mut self, dt: f32, is_grabbed: bool) {
        if self.closing {
            self.vel = Vec3::ZERO;
            self.ang_vel = Vec3::ZERO;
            return;
        }

        if self.is_fullscreen {
            self.vel = Vec3::ZERO;
            self.ang_vel = Vec3::ZERO;
            return;
        }

        // Nothing to integrate or damp: skip the per-window exp() calls.
        // (Grabbed windows are driven by pointer handlers, not here.)
        if self.vel == Vec3::ZERO && self.ang_vel == Vec3::ZERO {
            return;
        }

        // Integrate linear inertia after release (pointer drives position while grabbed)
        if !is_grabbed {
            self.pos += self.vel * dt;
        }

        // Integrate angular velocity continuously during both grab and inertial coasting
        let ang_speed = self.ang_vel.length();
        if ang_speed > 1e-4 {
            let axis = self.ang_vel / ang_speed;
            let dq = Quat::from_axis_angle(axis, ang_speed * dt);
            self.orientation = (dq * self.orientation).normalize();
        }

        // Slower angular damping while grabbed, smooth deceleration once released
        let lin_damp = (-5.5 * dt).exp();
        let ang_damp = if is_grabbed {
            (-3.2 * dt).exp()
        } else {
            (-6.5 * dt).exp()
        };
        self.vel *= lin_damp;
        self.ang_vel *= ang_damp;

        if self.vel.length_squared() < 1e-6 {
            self.vel = Vec3::ZERO;
        }
        if self.ang_vel.length_squared() < 1e-6 {
            self.ang_vel = Vec3::ZERO;
        }
    }

    pub fn step_anim(&mut self, dt: f32, is_focused: bool, is_hovered: bool, overview: bool) {
        let target_fs = if self.is_fullscreen && !self.closing {
            1.0
        } else {
            0.0
        };
        let target_focus = if is_focused && !self.closing && !self.is_fullscreen {
            1.0
        } else {
            0.0
        };
        let target_hover = if is_hovered && !self.closing && !self.is_fullscreen {
            1.0
        } else {
            0.0
        };
        let goal_tilt = if is_hovered && !self.closing && !self.is_fullscreen {
            self.target_hover_tilt
        } else {
            (0.0, 0.0)
        };

        // Overview spring: underdamped, so windows overshoot their grid
        // slot slightly and settle back with a bounce.
        self.ov_target = if overview && !self.closing { 1.0 } else { 0.0 };
        if self.ov_delay > 0.0 {
            self.ov_delay = (self.ov_delay - dt).max(0.0);
        } else if self.ov_x != self.ov_target || self.ov_vel != 0.0 {
            let k = 72.0_f32;
            let c = 9.5_f32;
            self.ov_vel += (k * (self.ov_target - self.ov_x) - c * self.ov_vel) * dt;
            self.ov_x += self.ov_vel * dt;
            if (self.ov_target - self.ov_x).abs() < 0.0015 && self.ov_vel.abs() < 0.02 {
                self.ov_x = self.ov_target;
                self.ov_vel = 0.0;
            }
        }

        // Fully settled: every approach() below is a no-op and neither
        // animation clock advances, so skip the exp() rates entirely.
        // (Mirrors is_settled(); the wobble in transform_parts is a pure
        // function of elapsed time and is unaffected.)
        if self.spawn_t >= 1.0
            && (!self.closing || self.close_t >= 1.0)
            && self.fullscreen_t == target_fs
            && self.focus_anim == target_focus
            && self.hover_anim == target_hover
            && self.cur_scale == self.target_scale
            && self.hover_tilt == goal_tilt
            && self.drag_bank == 0.0
            && self.drag_pitch_vel == 0.0
            && self.ov_delay <= 0.0
            && self.ov_x == self.ov_target
        {
            return;
        }

        let fast = 1.0 - (-16.0 * dt).exp();
        let med = 1.0 - (-11.0 * dt).exp();
        let bank_decay = 1.0 - (-10.0 * dt).exp();

        if self.spawn_t < 1.0 {
            self.spawn_t = (self.spawn_t + dt * 2.4).min(1.0);
        }
        if self.closing {
            self.close_t = (self.close_t + dt * 3.1).min(1.0);
        }

        self.fullscreen_t = approach(self.fullscreen_t, target_fs, fast);
        self.focus_anim = approach(self.focus_anim, target_focus, med);
        self.hover_anim = approach(self.hover_anim, target_hover, fast);

        self.cur_scale.0 = approach(self.cur_scale.0, self.target_scale.0, fast);
        self.cur_scale.1 = approach(self.cur_scale.1, self.target_scale.1, fast);
        self.hover_tilt.0 = approach(self.hover_tilt.0, goal_tilt.0, fast);
        self.hover_tilt.1 = approach(self.hover_tilt.1, goal_tilt.1, fast);

        self.drag_bank = approach(self.drag_bank, 0.0, bank_decay);
        self.drag_pitch_vel = approach(self.drag_pitch_vel, 0.0, bank_decay);
    }

    /// True when nothing about this window will change next frame
    /// (used to skip presenting frames while the scene is static).
    pub fn is_settled(&self, is_focused: bool, is_hovered: bool) -> bool {
        if self.spawn_t < 1.0 || (self.closing && self.close_t < 1.0) {
            return false;
        }
        if self.vel != Vec3::ZERO || self.ang_vel != Vec3::ZERO {
            return false;
        }
        if self.ov_delay > 0.0 || self.ov_x != self.ov_target {
            return false;
        }
        let target_fs = if self.is_fullscreen && !self.closing {
            1.0
        } else {
            0.0
        };
        if self.fullscreen_t != target_fs {
            return false;
        }
        let target_focus = if is_focused && !self.closing && !self.is_fullscreen {
            1.0
        } else {
            0.0
        };
        if self.focus_anim != target_focus {
            return false;
        }
        let target_hover = if is_hovered && !self.closing && !self.is_fullscreen {
            1.0
        } else {
            0.0
        };
        if self.hover_anim != target_hover {
            return false;
        }
        if self.cur_scale != self.target_scale {
            return false;
        }
        let goal_tilt = if is_hovered && !self.closing && !self.is_fullscreen {
            self.target_hover_tilt
        } else {
            (0.0, 0.0)
        };
        if self.hover_tilt != goal_tilt {
            return false;
        }
        self.drag_bank == 0.0 && self.drag_pitch_vel == 0.0
    }

    pub fn alpha(&self) -> f32 {
        let spawn_a = (self.spawn_t * 1.8).clamp(0.0, 1.0);
        let close_a = if self.closing {
            (1.0 - self.close_t * 1.15).clamp(0.0, 1.0)
        } else {
            1.0
        };
        spawn_a * close_a
    }

    pub fn aspect(&self) -> f32 {
        (self.cur_scale.0 * QUAD_HALF_W) / (self.cur_scale.1 * QUAD_HALF_H).max(0.001)
    }

    pub fn transform_parts(&self, elapsed: f32) -> (Vec3, Quat, Vec3) {
        let spawn_e = ease_out_back(self.spawn_t);
        let close_e = if self.closing {
            ease_in_back(self.close_t)
        } else {
            0.0
        };

        let wobble_damp = (1.0 - self.fullscreen_t).clamp(0.0, 1.0);
        let float_yaw = (elapsed * 1.15 + self.phase).sin() * 0.008 * wobble_damp;
        let float_pitch = (elapsed * 1.55 + self.phase * 1.7).cos() * 0.008 * wobble_damp;
        let float_roll = (elapsed * 0.95 + self.phase * 0.6).sin() * 0.007 * wobble_damp;

        let spawn_spin_y = (1.0 - spawn_e) * std::f32::consts::TAU;
        let spawn_tilt_x = (1.0 - spawn_e) * -0.55;
        let close_spin_z = close_e * std::f32::consts::TAU * 1.5;
        let close_spin_y = close_e * std::f32::consts::PI;

        let tilt_y = float_yaw + spawn_spin_y + close_spin_y + self.hover_tilt.0 * 0.14;
        let tilt_x = float_pitch - close_e * 0.45 + spawn_tilt_x - self.hover_tilt.1 * 0.14
            + self.drag_pitch_vel * wobble_damp;
        let roll_z = float_roll + self.drag_bank * wobble_damp + close_spin_z;

        let local_anim_rot = Quat::from_rotation_y(tilt_y)
            * Quat::from_rotation_x(tilt_x)
            * Quat::from_rotation_z(roll_z);
        let rot = (self.orientation * local_anim_rot).normalize();

        let normal = self.orientation * Vec3::Z;
        // Camera zoom is applied in the view projection (see
        // compute_view_proj) rather than moving windows along their normals,
        // so every display camera observes the exact same shared geometry.
        let pull = (self.focus_anim * 0.28 + self.hover_anim * 0.10) * wobble_damp;
        let spawn_push = (1.0 - spawn_e) * 2.4;
        let close_push = close_e * 3.0;
        let pos = self.pos + normal * (pull - spawn_push - close_push);

        let scale_mult = spawn_e.max(0.01)
            * (1.0 - close_e).max(0.0)
            * (1.0 + self.focus_anim * 0.035 * wobble_damp);
        let mut scale = Vec3::new(
            self.cur_scale.0 * scale_mult,
            self.cur_scale.1 * scale_mult,
            1.0,
        );

        // Overview: fly to the grid slot, flatten facing the camera, and
        // shrink to fit just for the overview. `ov_x` overshoots past 1 on
        // entry/exit (spring), which extrapolates the position slightly
        // beyond the slot for a bouncy settle; rotation/scale use the
        // clamped value. Hovered windows lift toward the camera a touch.
        if self.ov_x.abs() > 0.0005 || self.ov_target > 0.5 {
            let e_pos = self.ov_x;
            let e_rot = self.ov_x.clamp(0.0, 1.0);
            let ov_mult = spawn_e.max(0.01)
                * (1.0 - close_e).max(0.0)
                * (1.0 + self.hover_anim * 0.07 * e_rot);
            let ov_scale = Vec3::new(self.ov_scale.0 * ov_mult, self.ov_scale.1 * ov_mult, 1.0);
            scale = scale.lerp(ov_scale, e_rot);
            let lifted = self.ov_pos + self.ov_lift_dir * (self.hover_anim * 0.12 * e_rot);
            let pos = pos.lerp(lifted, e_pos);
            let rot = rot.slerp(self.ov_quat, e_rot);
            return (pos, rot, scale);
        }

        (pos, rot, scale)
    }

    pub fn model_matrix(&self, elapsed: f32) -> Mat4 {
        let (pos, rot, scale) = self.transform_parts(elapsed);
        Mat4::from_scale_rotation_translation(scale, rot, pos)
    }

    pub fn is_visible(&self, vp: Mat4, elapsed: f32) -> bool {
        let model = self.model_matrix(elapsed);
        let corners = [
            Vec3::ZERO,
            Vec3::new(-QUAD_HALF_W, -QUAD_HALF_H, 0.0),
            Vec3::new(QUAD_HALF_W, -QUAD_HALF_H, 0.0),
            Vec3::new(QUAD_HALF_W, QUAD_HALF_H, 0.0),
            Vec3::new(-QUAD_HALF_W, QUAD_HALF_H, 0.0),
        ];

        for c in corners {
            let world = model.transform_point3(c);
            let clip = vp * world.extend(1.0);
            if clip.w > 0.05 {
                let nx = clip.x / clip.w;
                let ny = clip.y / clip.w;
                if nx.abs() <= 1.05 && ny.abs() <= 1.05 {
                    return true;
                }
            }
        }
        false
    }

    pub fn screen_center_dist_sq(&self, vp: Mat4, elapsed: f32) -> Option<f32> {
        let (pos, _, _) = self.transform_parts(elapsed);
        let clip = vp * pos.extend(1.0);
        if clip.w <= 0.05 {
            return None;
        }
        let nx = clip.x / clip.w;
        let ny = clip.y / clip.w;
        Some(nx * nx + ny * ny)
    }
}

/// Checks and resolves collisions between two oriented 3D bounding boxes (OBB via SAT).
pub(crate) fn resolve_window_collisions(windows: &mut [Window3D], grabbed_idx: Option<usize>) {
    let n = windows.len();
    if n < 2 {
        return;
    }

    // Extents and orientation axes never change during resolution (only
    // positions/velocities do), so precompute them once instead of
    // re-rotating quaternions for every pair in every iteration.
    let cache: Vec<(Vec3, [Vec3; 3])> = windows
        .iter()
        .map(|w| {
            let r = w.orientation;
            (w.half_extents(), [r * Vec3::X, r * Vec3::Y, r * Vec3::Z])
        })
        .collect();

    for _iter in 0..3 {
        let mut moved = false;
        for i in 0..n {
            for j in (i + 1)..n {
                if windows[i].closing
                    || windows[j].closing
                    || windows[i].is_fullscreen
                    || windows[j].is_fullscreen
                {
                    continue;
                }

                let pos_a = windows[i].pos;
                let pos_b = windows[j].pos;
                let ext_a = cache[i].0;
                let ext_b = cache[j].0;

                // Broad-phase bounding sphere rejection
                let r_sum = ext_a.length() + ext_b.length();
                if (pos_b - pos_a).length_squared() > r_sum * r_sum {
                    continue;
                }

                let axes_a = cache[i].1;
                let axes_b = cache[j].1;

                let t_vec = pos_b - pos_a;
                let mut min_pen = f32::MAX;
                let mut best_axis = Vec3::X;
                let mut separated = false;

                // Full 15-axis OBB SAT: 3 face axes from each box and 9 edge cross products.
                let mut test_axes = [Vec3::ZERO; 15];
                let mut axis_count = 0;
                for &axis in axes_a.iter().chain(axes_b.iter()) {
                    if axis.length_squared() > 1e-8 {
                        test_axes[axis_count] = axis.normalize();
                        axis_count += 1;
                    }
                }
                for &a in &axes_a {
                    for &b in &axes_b {
                        let cross = a.cross(b);
                        if cross.length_squared() > 1e-8 {
                            test_axes[axis_count] = cross.normalize();
                            axis_count += 1;
                        }
                    }
                }

                for &u in &test_axes[..axis_count] {
                    let ra = ext_a.x * axes_a[0].dot(u).abs()
                        + ext_a.y * axes_a[1].dot(u).abs()
                        + ext_a.z * axes_a[2].dot(u).abs();
                    let rb = ext_b.x * axes_b[0].dot(u).abs()
                        + ext_b.y * axes_b[1].dot(u).abs()
                        + ext_b.z * axes_b[2].dot(u).abs();
                    let dist = t_vec.dot(u).abs();
                    let pen = (ra + rb) - dist;

                    if pen <= 0.0 {
                        separated = true;
                        break;
                    }
                    if pen < min_pen {
                        min_pen = pen;
                        best_axis = if t_vec.dot(u) >= 0.0 { u } else { -u };
                    }
                }

                if separated || min_pen <= 0.0 || min_pen == f32::MAX {
                    continue;
                }

                let (w_a, w_b) = if grabbed_idx == Some(i) {
                    (0.0, 1.0)
                } else if grabbed_idx == Some(j) {
                    (1.0, 0.0)
                } else {
                    (0.5, 0.5)
                };

                let push = best_axis * (min_pen * 1.02);
                windows[i].pos -= push * w_a;
                windows[j].pos += push * w_b;
                moved = true;

                // Impulse exchange along the collision normal
                let rel_vel = windows[j].vel - windows[i].vel;
                let vel_along_normal = rel_vel.dot(best_axis);
                if vel_along_normal < 0.0 {
                    let restitution = 0.42;
                    let impulse = -(1.0 + restitution) * vel_along_normal;
                    windows[i].vel -= best_axis * (impulse * w_a);
                    windows[j].vel += best_axis * (impulse * w_b);

                    // Subtle rotational torque on off-center impacts
                    let spin_kick = (impulse * 0.65).clamp(-2.5, 2.5);
                    if w_b > 0.0 {
                        let normal_b = windows[j].orientation * Vec3::Z;
                        windows[j].ang_vel += best_axis.cross(normal_b) * spin_kick * 0.35;
                    }
                    if w_a > 0.0 {
                        let normal_a = windows[i].orientation * Vec3::Z;
                        windows[i].ang_vel -= best_axis.cross(normal_a) * spin_kick * 0.35;
                    }
                }
            }
        }
        // No pair collided this iteration: state is unchanged, so any
        // further iteration would repeat the identical SAT verdicts.
        if !moved {
            break;
        }
    }
}

pub(crate) struct Layer3D {
    pub surface: LayerSurface,
    pub logical_size: (f64, f64),
    pub tex_logical_size: (f64, f64),
    pub tex_origin: (f64, f64),
    pub quad_scale: (f32, f32),
    pub offscreen: Option<(Size<i32, BufferCoord>, GlesTexture)>,
    pub dirty: bool,
    pub spawn_t: f32,
}

impl Layer3D {
    pub fn update_size(&mut self, w: i32, h: i32) {
        if w > 0 && h > 0 {
            // Note: deliberately does not set `dirty`. This is called from the
            // render loop right after the surface texture was (re-)rendered at
            // exactly this size, so marking dirty would force one redundant
            // full re-render per resize. New content sets dirty via commit.
            self.logical_size = (w as f64, h as f64);
            self.quad_scale = (
                (w as f32 / REF_WIN_W).clamp(0.08, 1.6),
                (h as f32 / REF_WIN_H).clamp(0.05, 1.6),
            );
        }
    }

    pub fn step_anim(&mut self, dt: f32) {
        if self.spawn_t < 1.0 {
            self.spawn_t = (self.spawn_t + dt * 3.2).min(1.0);
        }
    }

    pub fn is_settled(&self) -> bool {
        self.spawn_t >= 1.0
    }

    pub fn aspect(&self) -> f32 {
        (self.quad_scale.0 * QUAD_HALF_W) / (self.quad_scale.1 * QUAD_HALF_H).max(0.001)
    }

    pub fn transform_parts(
        &self,
        cam_pos: Vec3,
        cam_yaw: f32,
        cam_pitch: f32,
        stack_idx: usize,
    ) -> (Vec3, Quat, Vec3) {
        let e = ease_out_back(self.spawn_t);
        let hud_radius = 1.75_f32 + (1.0 - e) * 0.8;
        let pitch_offset = -(stack_idx as f32) * 0.14 + (1.0 - e) * 0.25;
        let p = (cam_pitch + pitch_offset).clamp(-1.2, 1.2);
        let dir = dir_from_yaw_pitch(cam_yaw, p);
        let pos = cam_pos + dir * hud_radius;
        let rot = Quat::from_rotation_y(-cam_yaw) * Quat::from_rotation_x(p);
        let scale = Vec3::new(self.quad_scale.0 * e, self.quad_scale.1 * e, 1.0);
        (pos, rot, scale)
    }

    pub fn model_matrix(&self, cam_pos: Vec3, cam_yaw: f32, cam_pitch: f32, stack_idx: usize) -> Mat4 {
        let (pos, rot, scale) = self.transform_parts(cam_pos, cam_yaw, cam_pitch, stack_idx);
        Mat4::from_scale_rotation_translation(scale, rot, pos)
    }
}

pub(crate) struct Popup3D {
    pub surface: PopupSurface,
    pub rel_rect: Rectangle<i32, Logical>,
    pub tex_logical_size: (f64, f64),
    pub tex_origin: (f64, f64),
    pub visible: bool,
    pub offscreen: Option<(Size<i32, BufferCoord>, GlesTexture)>,
    pub dirty: bool,
    pub spawn_t: f32,
}

impl Popup3D {
    pub fn new(surface: PopupSurface, rel_rect: Rectangle<i32, Logical>) -> Self {
        let init_w = rel_rect.size.w.max(1) as f64;
        let init_h = rel_rect.size.h.max(1) as f64;
        Self {
            surface,
            rel_rect,
            tex_logical_size: (init_w, init_h),
            tex_origin: (0.0, 0.0),
            visible: false,
            offscreen: None,
            dirty: true,
            spawn_t: 0.0,
        }
    }

    pub fn step_anim(&mut self, dt: f32) {
        if self.spawn_t < 1.0 {
            self.spawn_t = (self.spawn_t + dt * 5.5).min(1.0);
        }
    }

    pub fn ease(&self) -> f32 {
        ease_out_back(self.spawn_t)
    }

    pub fn is_settled(&self) -> bool {
        self.spawn_t >= 1.0
    }
}

fn popup_parent(surface: &PopupSurface) -> Option<WlSurface> {
    with_states(surface.wl_surface(), |states| {
        states
            .data_map
            .get::<XdgPopupSurfaceData>()
            .and_then(|data| data.lock().unwrap_or_else(|e| e.into_inner()).parent.clone())
    })
}

pub(crate) fn compute_popup_model(
    popup_idx: usize,
    popups: &[Popup3D],
    windows: &[Window3D],
    layers: &[Layer3D],
    focused_idx: usize,
    cam_pos: Vec3,
    cam_yaw: f32,
    cam_pitch: f32,
    elapsed: f32,
) -> Option<(Mat4, f32, f32)> {
    let popup = popups.get(popup_idx)?;
    if !popup.visible || !popup.surface.alive() {
        return None;
    }

    let mut cur_parent = popup_parent(&popup.surface);
    let mut acc_x = popup.rel_rect.loc.x as f32;
    let mut acc_y = popup.rel_rect.loc.y as f32;
    let mut depth_level = 1_usize;

    for _ in 0..8 {
        let Some(ref p_surf) = cur_parent else {
            break;
        };
        if let Some(parent_p) = popups.iter().find(|pp| pp.surface.wl_surface() == p_surf) {
            acc_x += parent_p.rel_rect.loc.x as f32;
            acc_y += parent_p.rel_rect.loc.y as f32;
            depth_level += 1;
            cur_parent = popup_parent(&parent_p.surface);
        } else {
            break;
        }
    }

    let mut parent_parts = None;
    // Base sort depth of the root parent surface, matching how the renderer
    // orders that surface (windows use distance to camera, layers use 1.5).
    let mut parent_base_depth = None;
    if let Some(root_surf) = cur_parent.as_ref() {
        if let Some(win) = windows.iter().find(|w| w.surface.wl_surface() == root_surf) {
            let (p_pos, p_rot, p_scale) = win.transform_parts(elapsed);
            parent_base_depth = Some((p_pos - cam_pos).length());
            parent_parts = Some((
                p_pos,
                p_rot,
                p_scale,
                win.tex_logical_size.0.max(1.0) as f32,
                win.tex_logical_size.1.max(1.0) as f32,
                win.tex_origin.0 as f32,
                win.tex_origin.1 as f32,
            ));
        } else if let Some((layer_idx, layer)) = layers
            .iter()
            .enumerate()
            .find(|(_, l)| l.surface.wl_surface() == root_surf)
        {
            let (p_pos, p_rot, p_scale) =
                layer.transform_parts(cam_pos, cam_yaw, cam_pitch, layer_idx);
            // Keep in sync with the layer DrawCall sort_depth in render.rs.
            parent_base_depth = Some(1.5_f32);
            parent_parts = Some((
                p_pos,
                p_rot,
                p_scale,
                layer.tex_logical_size.0.max(1.0) as f32,
                layer.tex_logical_size.1.max(1.0) as f32,
                layer.tex_origin.0 as f32,
                layer.tex_origin.1 as f32,
            ));
        }
    }
    let mut used_fallback = false;
    let parent_parts = match parent_parts {
        Some(parts) => Some(parts),
        None => {
            used_fallback = true;
            windows.get(focused_idx).map(|win| {
                let (p_pos, p_rot, p_scale) = win.transform_parts(elapsed);
                (
                    p_pos,
                    p_rot,
                    p_scale,
                    win.tex_logical_size.0.max(1.0) as f32,
                    win.tex_logical_size.1.max(1.0) as f32,
                    win.tex_origin.0 as f32,
                    win.tex_origin.1 as f32,
                )
            })
        }
    }?;
    let (p_pos, p_rot, p_scale, parent_w, parent_h, parent_origin_x, parent_origin_y) =
        parent_parts;
    if used_fallback {
        parent_base_depth = Some((p_pos - cam_pos).length());
    }
    let base_depth = parent_base_depth.unwrap_or_else(|| (p_pos - cam_pos).length());
    let pop_w = popup.tex_logical_size.0.max(1.0) as f32;
    let pop_h = popup.tex_logical_size.1.max(1.0) as f32;

    let ease = popup.ease();

    let cx_log = acc_x + popup.tex_origin.0 as f32 + pop_w * 0.5;
    let cy_log = acc_y + popup.tex_origin.1 as f32 + pop_h * 0.5;
    let u = (cx_log - parent_origin_x) / parent_w;
    let v = (cy_log - parent_origin_y) / parent_h;

    let local_x = (u * 2.0 - 1.0) * QUAD_HALF_W * p_scale.x;
    let local_y = (1.0 - v * 2.0) * QUAD_HALF_H * p_scale.y;
    // Each nesting level floats the menu further in front of its parent so
    // nested dropdowns stack in increasing closeness, always above the window
    // or layer surface that owns them.
    let z_lift = 0.11 * (depth_level as f32) + (1.0 - ease) * 0.12;

    let world_pos = p_pos + p_rot * Vec3::new(local_x, local_y, z_lift);
    let sx = (p_scale.x * (pop_w / parent_w) * ease).max(0.005);
    let sy = (p_scale.y * (pop_h / parent_h) * ease).max(0.005);
    let scale = Vec3::new(sx, sy, 1.0);
    let aspect = (sx * QUAD_HALF_W) / (sy * QUAD_HALF_H).max(0.001);
    // Sorting by the parent's own depth minus the lift (instead of the radial
    // distance of the offset popup centre) guarantees a menu is never sorted
    // behind its parent just because it sits near the window's edge.
    let depth = (base_depth - z_lift).max(0.05);

    Some((
        Mat4::from_scale_rotation_translation(scale, p_rot, world_pos),
        depth,
        aspect,
    ))
}

/// World-space eye position after applying the camera's zoom offset.
/// Positive `cam_dist` pulls the eye backwards along the view direction
/// (zoom out); negative values push it forward (zoom in).
pub(crate) fn camera_eye(cam_pos: Vec3, cam_yaw: f32, cam_pitch: f32, cam_dist: f32) -> Vec3 {
    let dir = dir_from_yaw_pitch(cam_yaw, cam_pitch);
    cam_pos - dir * cam_dist
}

pub(crate) fn compute_view_proj(
    size: Size<i32, Physical>,
    cam_pos: Vec3,
    cam_yaw: f32,
    cam_pitch: f32,
    cam_dist: f32,
    is_tty: bool,
) -> Mat4 {
    let aspect = size.w.max(1) as f32 / size.h.max(1) as f32;
    let mut proj = Mat4::perspective_rh_gl(FOV_Y_DEG.to_radians(), aspect, 0.05, 100.0);
    if is_tty {
        proj.y_axis.y = -proj.y_axis.y;
    }
    let dir = dir_from_yaw_pitch(cam_yaw, cam_pitch);
    let eye = camera_eye(cam_pos, cam_yaw, cam_pitch, cam_dist);
    let view = Mat4::look_at_rh(eye, eye + dir, Vec3::Y);
    proj * view
}

pub(crate) fn raycast_quad(
    ray_orig: Vec3,
    ray_dir: Vec3,
    inv_model: Mat4,
    tex_logical_size: (f64, f64),
    tex_origin: (f64, f64),
) -> Option<(f32, (f64, f64), (f32, f32))> {
    let local_orig = inv_model.transform_point3(ray_orig);
    let local_dir = inv_model.transform_vector3(ray_dir);
    if local_dir.z.abs() < 1e-6 {
        return None;
    }
    let t = -local_orig.z / local_dir.z;
    if t <= 0.0 {
        return None;
    }
    let hit = local_orig + local_dir * t;
    if hit.x.abs() <= QUAD_HALF_W && hit.y.abs() <= QUAD_HALF_H {
        let nx = hit.x / QUAD_HALF_W;
        let ny = hit.y / QUAD_HALF_H;
        let u = ((nx + 1.0) * 0.5) as f64;
        let v = ((1.0 - ny) * 0.5) as f64;
        Some((
            t,
            (
                tex_origin.0 + u * tex_logical_size.0,
                tex_origin.1 + v * tex_logical_size.1,
            ),
            (nx, ny),
        ))
    } else {
        None
    }
}