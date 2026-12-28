//! libfpv's C API (libfpv.h from the release in LIBFPV_VERSION, in bin/), loaded at
//! runtime from the libfpv.dll next to the mod's own DLL.
//!
//! Loading it ourselves (LoadLibraryExW with the full path) instead of
//! linking an import library means Windows doesn't have to find libfpv.dll on
//! the game's search path, and the mod can log a clear message when the file
//! is missing. The struct layouts below mirror the header field by field;
//! tools/check_layout.c prints the C sizes they are checked against
//! (see `layout_sizes` at the bottom and docs/TESTING.md).

#![allow(non_camel_case_types, dead_code)]

use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::OnceLock;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
    LoadLibraryExW,
};
use windows::core::{PCSTR, PCWSTR};

pub const ABI_VERSION: u32 = 1;
pub const VERSION_STRING: &str = include_str!("../LIBFPV_VERSION").trim_ascii();

pub type fpv_result = c_int;
pub const FPV_OK: fpv_result = 0;

pub type fpv_axis = c_int;
pub const FPV_AXIS_POS_X: fpv_axis = 0;
pub const FPV_AXIS_NEG_X: fpv_axis = 1;
pub const FPV_AXIS_POS_Y: fpv_axis = 2;
pub const FPV_AXIS_NEG_Y: fpv_axis = 3;
pub const FPV_AXIS_POS_Z: fpv_axis = 4;
pub const FPV_AXIS_NEG_Z: fpv_axis = 5;

/// libfpv.h `fpv_wind_source`: a rotor or a jet that moves the air.
/// `fpv_pilot_features`.
pub const FPV_PILOT_STAND_IN: u32 = 1 << 0;
pub const FPV_PILOT_POSE: u32 = 1 << 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct fpv_pilot_config {
    pub struct_size: u32,
    pub features: u32,
    pub stand_in_distance: f32,
    pub stand_in_return_distance: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct fpv_wind_source {
    pub position: [f32; 3],
    pub direction: [f32; 3],
    pub speed: f32,
    pub radius: f32,
    pub kind: u32,
}

const _: () = assert!(std::mem::size_of::<fpv_wind_source>() == 36);

pub const FPV_WIND_SOURCE_JET: u32 = 1;
pub const FPV_MAX_WIND_SOURCES: usize = 32;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct fpv_coord_system {
    pub right: fpv_axis,
    pub up: fpv_axis,
    pub forward: fpv_axis,
    pub units_per_meter: f32,
}

pub type fpv_log_level = c_int;
pub const FPV_LOG_DEBUG: fpv_log_level = 0;
pub const FPV_LOG_INFO: fpv_log_level = 1;
pub const FPV_LOG_WARN: fpv_log_level = 2;
pub const FPV_LOG_ERROR: fpv_log_level = 3;

pub type fpv_log_fn = unsafe extern "C" fn(user: *mut c_void, level: fpv_log_level, message: *const c_char);

pub const FPV_TIMING_THREAD: c_int = 0;

pub const FPV_INIT_NO_DEVICE_INPUT: u32 = 1 << 0;
pub const FPV_INIT_NO_CONFIGURATOR: u32 = 1 << 1;
pub const FPV_INIT_NO_AUTO_PAUSE: u32 = 1 << 2;
pub const FPV_INIT_NO_LENS_DISTORTION: u32 = 1 << 3;
pub const FPV_INIT_VIDEO_FEED: u32 = 1 << 4;

#[repr(C)]
pub struct fpv_global_config {
    pub struct_size: u32,
    pub data_dir: *const c_char,
    pub coords: fpv_coord_system,
    pub log: Option<fpv_log_fn>,
    pub log_user: *mut c_void,
    pub log_level: fpv_log_level,
    pub configurator_port: c_int,
    pub timing: c_int,
    pub sim_rate_hz: f32,
    pub auto_pause_seconds: f32,
    pub flags: u32,
    pub host_name: *const c_char,
    pub host_build: *const c_char,
    pub host_url: *const c_char,
    pub host_title: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct fpv_raycast_hit {
    pub distance: f32,
    pub normal: [f32; 3],
    pub material: u8,
    pub object_id: u32,
}

pub type fpv_raycast_fn = unsafe extern "C" fn(
    user: *mut c_void,
    origin: *const f32,
    direction: *const f32,
    max_distance: f32,
    out_hit: *mut fpv_raycast_hit,
) -> c_int;

/// `object_position` and `object_rotation` are set: the hit thing can move.
pub const FPV_RAYCAST_HIT_POSE: u32 = 1;

/// A hit that can say where the thing it hit is this frame (moving
/// surfaces: lifts, the walking mausoleums). libfpv sets `struct_size`;
/// nothing past it is written.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct fpv_raycast_hit_ex {
    pub struct_size: u32,
    pub hit: fpv_raycast_hit,
    pub flags: u32,
    pub object_position: [f32; 3],
    /// Quaternion x, y, z, w.
    pub object_rotation: [f32; 4],
}

pub type fpv_raycast_ex_fn = unsafe extern "C" fn(
    user: *mut c_void,
    origin: *const f32,
    direction: *const f32,
    max_distance: f32,
    out_hit: *mut fpv_raycast_hit_ex,
) -> c_int;

/// Collision triangles for libfpv (copied by the call that takes them).
#[repr(C)]
pub struct fpv_mesh {
    /// x, y, z per vertex.
    pub positions: *const f32,
    pub vertex_count: u32,
    /// Bytes between vertices, 0: 12.
    pub vertex_stride: u32,
    /// Three per triangle; null: the vertices as they come.
    pub indices: *const u32,
    pub triangle_count: u32,
    /// A material per triangle, or null: `material` for all.
    pub materials: *const u8,
    pub material: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct fpv_transform {
    pub position: [f32; 3],
    /// Quaternion x, y, z, w.
    pub rotation: [f32; 4],
    pub scale: [f32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct fpv_material {
    pub restitution: f32,
    pub friction: f32,
    pub flags: u32,
}

/// The surface carries what rests on it, as the game's own characters ride
/// it. Since libfpv 1.11.0.
pub const FPV_MATERIAL_CARRIES: u32 = 1 << 3;

pub enum fpv_drone {}

#[repr(C)]
pub struct fpv_drone_desc {
    pub struct_size: u32,
    pub preset: *const c_char,
    pub position: [f32; 3],
    pub rotation: [f32; 4],
    pub pilot_position: [f32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct fpv_camera {
    pub position: [f32; 3],
    pub rotation: [f32; 4],
    pub forward: [f32; 3],
    pub up: [f32; 3],
    pub right: [f32; 3],
    pub fov_y_degrees: f32,
    pub aspect_hint: f32,
    pub near_plane: f32,
    pub distortion_k1: f32,
    pub distortion_k2: f32,
    pub distortion_zoom: f32,
}

pub const FPV_MOTOR_BURNED_OUT: u32 = 1 << 0;
pub const FPV_MOTOR_DAMAGED: u32 = 1 << 1;
pub const FPV_MOTOR_PROP_BROKEN: u32 = 1 << 2;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct fpv_motor_state {
    pub rpm: f32,
    pub thrust_newton: f32,
    pub current_amp: f32,
    pub temperature_c: f32,
    pub command: f32,
    pub prop_damage: f32,
    pub position: [f32; 3],
    pub spin_direction: f32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct fpv_battery_state {
    pub voltage: f32,
    pub cell_voltage: f32,
    pub current_amp: f32,
    pub mah_drawn: f32,
    pub capacity_mah: f32,
    pub cell_count: u32,
}

pub const FPV_DRONE_ARMED: u32 = 1 << 0;
pub const FPV_DRONE_FAILSAFE: u32 = 1 << 1;
pub const FPV_DRONE_CRASHED: u32 = 1 << 2;
pub const FPV_DRONE_BEEPER: u32 = 1 << 3;
pub const FPV_DRONE_PAUSED: u32 = 1 << 4;
pub const FPV_DRONE_ON_GROUND: u32 = 1 << 5;
pub const FPV_DRONE_MODE_ANGLE: u32 = 1 << 6;
pub const FPV_DRONE_MODE_HORIZON: u32 = 1 << 7;
pub const FPV_DRONE_TURTLE: u32 = 1 << 8;
pub const FPV_DRONE_OSD_DISABLED: u32 = 1 << 9;
pub const FPV_DRONE_RADIO_ACTIVE: u32 = 1 << 10;
pub const FPV_DRONE_HEARD_FROM_PILOT: u32 = 1 << 12;
/// The frame is a recording's (F8 > Replay), not the live drone's.
pub const FPV_DRONE_REPLAY: u32 = 1 << 13;
/// Held at the spawn point after the overlay's Respawn, until a ray down
/// finds the ground there (10 s at most). Since libfpv 1.11.0.
pub const FPV_DRONE_WAITING_FOR_GROUND: u32 = 1 << 14;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct fpv_impact {
    pub position: [f32; 3],
    pub normal: [f32; 3],
    pub speed: f32,
    pub impulse: f32,
    pub material: u8,
    pub object_id: u32,
    pub motor_index: i32,
}

pub const FPV_MAX_IMPACTS: usize = 16;
pub const FPV_OSD_ROWS: usize = 16;
pub const FPV_OSD_COLS: usize = 30;
pub const FPV_CHANNEL_COUNT: usize = 10;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct fpv_video_state {
    pub noise: f32,
    pub breakup: f32,
    pub signal_strength: f32,
    pub is_digital: u32,
}

pub const FPV_VIDEO_FEED_NOISE: u32 = 1 << 0;
pub const FPV_VIDEO_FEED_RESOLUTION: u32 = 1 << 1;
pub const FPV_VIDEO_FEED_OSD_IN_SIGNAL: u32 = 1 << 2;
pub const FPV_VIDEO_NTSC: u32 = 0;
pub const FPV_VIDEO_PAL: u32 = 1;
pub const FPV_VIDEO_DIGITAL: u32 = 2;
pub const FPV_VIDEO_MAX_LINES: usize = 320;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct fpv_video_feed {
    pub flags: u32,
    pub system: u32,
    pub picture_aspect: f32,
    pub raster_width: u32,
    pub raster_height: u32,
    pub luma_cycles: f32,
    pub chroma_cycles: f32,
    pub subcarrier_cycles: f32,
    pub sharpening: f32,
    pub field: u32,
    pub field_parity: u32,
    pub roll: f32,
    pub seed: f32,
    pub interference: [f32; 4],
    pub block_errors: f32,
    pub softness: f32,
    pub frozen: u32,
    pub rssi_dbm: f32,
    pub cnr_db: f32,
    pub osd_style: u32,
    pub line_count: u32,
    pub lines: [u8; FPV_VIDEO_MAX_LINES * 8],
    pub chroma_boost: f32,
    pub chroma_tint: [f32; 2],
    pub hue_sweep: f32,
    pub display_aspect: f32,
    pub osd_rows: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct fpv_ghost {
    pub active: u32,
    pub flags: u32,
    pub time: f64,
    pub position: [f32; 3],
    pub rotation: [f32; 4],
    pub velocity: [f32; 3],
    pub motor_rpm: [f32; 4],
    pub motor_position: [[f32; 3]; 4],
    pub prop_damage: [f32; 4],
}

/// `fpv_frame.camera_kind`: a replay's free camera, which the player flies
/// around the drone (0: the drone's own camera).
pub const FPV_CAMERA_FREE: u32 = 2;

/// The replay or ghost libfpv plays (`fpv_replay_get_state`).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct fpv_replay_state {
    pub struct_size: u32,
    pub playing: i32,
    pub paused: i32,
    pub speed: f32,
    pub time: f64,
    pub duration: f64,
    pub ghost: i32,
}

#[cfg(feature = "debug-tools")]
#[repr(C)]
pub struct fpv_replay_options {
    pub struct_size: u32,
    pub camera: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct fpv_frame {
    pub struct_size: u32,
    pub sim_time: f64,
    pub flags: u32,
    pub arming_disable_flags: u32,
    pub arming_disable_text: [c_char; 96],
    pub position: [f32; 3],
    pub rotation: [f32; 4],
    pub velocity: [f32; 3],
    pub angular_velocity: [f32; 3],
    pub speed_kmh: f32,
    pub altitude: f32,
    pub camera: fpv_camera,
    pub chase_camera: fpv_camera,
    pub los_camera: fpv_camera,
    pub motors: [fpv_motor_state; 4],
    pub battery: fpv_battery_state,
    pub video: fpv_video_state,
    pub impact_count: u32,
    pub impacts: [fpv_impact; FPV_MAX_IMPACTS],
    pub osd: [u8; FPV_OSD_ROWS * FPV_OSD_COLS],
    pub osd_revision: u32,
    pub channels: [f32; FPV_CHANNEL_COUNT],
    pub wind: [f32; 3],
    pub portal_passes: u32,
    pub last_portal: i32,
    pub cargo_flags: u32,
    pub cargo_position: [f32; 3],
    pub cargo_velocity: [f32; 3],
    pub video_feed: fpv_video_feed,
    pub replay_time: f64,
    pub camera_kind: u32,
    pub reserved: fpv_camera,
    pub ghost: fpv_ghost,
    /// Since libfpv 1.10.0: Betaflight's whole OSD canvas (30 x 16 analog,
    /// 53 x 20 HD), row major in rows of FPV_OSD_MAX_COLS.
    pub osd_canvas_cols: u32,
    pub osd_canvas_rows: u32,
    pub osd_canvas: [u8; FPV_OSD_MAX_ROWS * FPV_OSD_MAX_COLS],
    /// A digital link's warning in the goggles (0: none, 1: weak, 2: lost);
    /// `fpv_osd_draw_data` draws it, a line along the bottom of the screen.
    pub video_link_warning: u32,
}

/// The biggest OSD canvas (fpv_frame.osd_canvas), since libfpv 1.10.0.
pub const FPV_OSD_MAX_COLS: usize = 60;
pub const FPV_OSD_MAX_ROWS: usize = 22;

impl fpv_frame {
    pub fn zeroed() -> Box<Self> {
        // SAFETY: every field of fpv_frame is plain data for which all-zero
        // bytes are a valid value.
        let mut f: Box<Self> = unsafe { Box::new(std::mem::zeroed()) };
        f.struct_size = std::mem::size_of::<Self>() as u32;
        f
    }

    pub fn arming_text(&self) -> String {
        let bytes: Vec<u8> = self
            .arming_disable_text
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

pub type fpv_view = c_int;
pub const FPV_VIEW_FPV: fpv_view = 0;
#[cfg(test)]
pub const FPV_VIEW_CHASE: fpv_view = 1;
/// The game's own camera on the pilot's side (the mod's LOS view, and the
/// pilot view after F): libfpv hears the drone and draws its collision view
/// from the listener the mod gives (`fpv_audio_set_listener`).
pub const FPV_VIEW_PILOT: fpv_view = 3;

#[repr(C)]
pub struct fpv_rc_link_config {
    pub struct_size: u32,
    pub enabled: i32,
    pub mode: u32,
    pub max_power_mw: u32,
    pub dynamic_power: i32,
}

pub const FPV_SIM_NO_BATTERY_DRAIN: u32 = 1 << 0;
pub const FPV_SIM_NO_DAMAGE: u32 = 1 << 1;

pub const FPV_INPUT_SOURCE_NONE: c_int = 0;
pub const FPV_INPUT_SOURCE_RADIO: c_int = 1;
pub const FPV_INPUT_SOURCE_GAMEPAD: c_int = 2;
pub const FPV_INPUT_SOURCE_KEYBOARD: c_int = 3;
pub const FPV_INPUT_SOURCE_HOST: c_int = 4;

#[repr(C)]
pub struct fpv_input_status {
    pub struct_size: u32,
    pub source: c_int,
    pub device_name: [c_char; 128],
    pub needs_setup: c_int,
    pub device_count: c_int,
}

// fpv_key
pub const FPV_KEY_TAB: c_int = 9;
pub const FPV_KEY_ENTER: c_int = 13;
pub const FPV_KEY_ESCAPE: c_int = 27;
pub const FPV_KEY_SPACE: c_int = 32;
pub const FPV_KEY_LEFT: c_int = 256;
pub const FPV_KEY_RIGHT: c_int = 257;
pub const FPV_KEY_UP: c_int = 258;
pub const FPV_KEY_DOWN: c_int = 259;
pub const FPV_KEY_PAGE_UP: c_int = 260;
pub const FPV_KEY_PAGE_DOWN: c_int = 261;
pub const FPV_KEY_HOME: c_int = 262;
pub const FPV_KEY_END: c_int = 263;
pub const FPV_KEY_INSERT: c_int = 264;
pub const FPV_KEY_DELETE: c_int = 265;
pub const FPV_KEY_BACKSPACE: c_int = 266;
pub const FPV_KEY_LSHIFT: c_int = 267;
pub const FPV_KEY_RSHIFT: c_int = 268;
pub const FPV_KEY_LCTRL: c_int = 269;
pub const FPV_KEY_RCTRL: c_int = 270;
pub const FPV_KEY_LALT: c_int = 271;
pub const FPV_KEY_RALT: c_int = 272;
pub const FPV_KEY_F1: c_int = 273;

pub const FPV_CONTROL_INSTANT: u32 = 0;
pub const FPV_GAMEPAD_NONE: i32 = -1;

#[repr(C)]
pub struct fpv_control_desc {
    pub struct_size: u32,
    pub id: u32,
    pub name: *const c_char,
    pub label: *const c_char,
    pub kind: u32,
    pub key: i32,
    pub gamepad_button: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct fpv_draw_vertex {
    pub pos: [f32; 2],
    pub uv: [f32; 2],
    pub color: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct fpv_draw_cmd {
    pub clip_rect: [f32; 4],
    pub texture_id: u64,
    pub index_offset: u32,
    pub index_count: u32,
    pub vertex_offset: u32,
}

#[repr(C)]
pub struct fpv_draw_list {
    pub vertices: *const fpv_draw_vertex,
    pub vertex_count: u32,
    pub indices: *const u32,
    pub index_count: u32,
    pub commands: *const fpv_draw_cmd,
    pub command_count: u32,
}

#[repr(C)]
pub struct fpv_draw_data {
    pub display_size: [f32; 2],
    pub list_count: u32,
    pub lists: *const fpv_draw_list,
    pub total_vertex_count: u32,
    pub total_index_count: u32,
}

pub const FPV_TEXTURE_OVERLAY_FONT: u64 = 1;
pub const FPV_TEXTURE_OSD_FONT: u64 = 2;
/// Since libfpv 1.10.0: the HD OSD font, drawn with linear filtering; libfpv
/// uses it for an HD canvas once the host has asked for it (fpv_texture_get).
pub const FPV_TEXTURE_OSD_FONT_HD: u64 = 3;

#[repr(C)]
pub struct fpv_texture {
    pub width: u32,
    pub height: u32,
    pub rgba: *const u8,
    pub revision: u32,
}

pub const FPV_OSD_STYLE_ANALOG: u32 = 0;
pub const FPV_OSD_STYLE_HD: u32 = 1;

macro_rules! fpv_api {
    ($( $(#[$when:meta])? fn $name:ident ( $($arg:ident : $ty:ty),* ) $(-> $ret:ty)? ; )*) => {
        /// libfpv's functions, resolved from libfpv.dll.
        pub struct Api {
            $( $(#[$when])? pub $name: unsafe extern "C" fn($($ty),*) $(-> $ret)?, )*
        }

        impl Api {
            unsafe fn resolve(module: HMODULE) -> Result<Self, String> {
                Ok(Self {
                    $( $(#[$when])? $name: {
                        let p = unsafe { GetProcAddress(module, PCSTR(concat!(stringify!($name), "\0").as_ptr())) };
                        match p {
                            Some(f) => unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "C" fn($($ty),*) $(-> $ret)?>(f) },
                            None => return Err(format!("libfpv.dll has no export {}", stringify!($name))),
                        }
                    }, )*
                })
            }
        }

        #[cfg(test)]
        impl Api {
            /// libfpv with every function a no-op returning zero (FPV_OK,
            /// null, false): tests swap in their own to record calls.
            pub fn stub() -> Self {
                $(
                    $(#[$when])?
                    #[allow(unused_variables)]
                    unsafe extern "C" fn $name($($arg: $ty),*) $(-> $ret)? {
                        unsafe { std::mem::zeroed() }
                    }
                )*
                Self { $( $(#[$when])? $name, )* }
            }
        }
    };
}

fpv_api! {
    fn fpv_abi_version() -> u32;
    fn fpv_version_string() -> *const c_char;
    fn fpv_result_string(result: fpv_result) -> *const c_char;
    fn fpv_last_error() -> *const c_char;
    fn fpv_coords_preset(preset: c_int, units_per_meter: f32) -> fpv_coord_system;
    fn fpv_global_config_defaults(config: *mut fpv_global_config);
    fn fpv_shared_data_dir(out: *mut c_char, out_size: u32) -> fpv_result;
    fn fpv_global_init(config: *const fpv_global_config) -> fpv_result;
    fn fpv_is_initialized() -> c_int;
    fn fpv_world_set_raycast_callback(callback: Option<fpv_raycast_fn>, user: *mut c_void);
    fn fpv_world_set_raycast_callback_ex(callback: Option<fpv_raycast_ex_fn>, user: *mut c_void);
    fn fpv_material_set(material_id: u8, material: *const fpv_material) -> fpv_result;
    fn fpv_surface_object_create(mesh: *const fpv_mesh, transform: *const fpv_transform, out_object_id: *mut u32) -> fpv_result;
    fn fpv_surface_object_move(object_id: u32, transform: *const fpv_transform) -> fpv_result;
    fn fpv_surface_object_delete(object_id: u32) -> fpv_result;
    fn fpv_drone_desc_defaults(desc: *mut fpv_drone_desc);
    fn fpv_drone_create(desc: *const fpv_drone_desc, out_drone: *mut *mut fpv_drone) -> fpv_result;
    fn fpv_drone_delete(drone: *mut fpv_drone) -> fpv_result;
    fn fpv_drone_reset(drone: *mut fpv_drone, position: *const f32, rotation: *const f32) -> fpv_result;
    fn fpv_drone_repair(drone: *mut fpv_drone) -> fpv_result;
    fn fpv_drone_damage_props(drone: *mut fpv_drone, motor_index: i32, amount: f32) -> fpv_result;
    fn fpv_drone_set_pilot_position(drone: *mut fpv_drone, position: *const f32) -> fpv_result;
    fn fpv_drone_set_preset(drone: *mut fpv_drone, preset: *const c_char) -> fpv_result;
    fn fpv_drone_push(drone: *mut fpv_drone, velocity: *const f32, replace: c_int) -> fpv_result;
    fn fpv_wind_set_sources(sources: *const fpv_wind_source, count: u32) -> fpv_result;
    fn fpv_wind_add_blast(position: *const f32, radius: f32) -> fpv_result;
    fn fpv_gps_set_home(position: *const f32) -> fpv_result;
    fn fpv_pilot_set_support(features: u32, stand_in_distance: f32, stand_in_return_distance: f32) -> fpv_result;
    fn fpv_pilot_get_config(config: *mut fpv_pilot_config) -> fpv_result;
    fn fpv_drone_tick(drone: *mut fpv_drone, frame_dt: f32, frame: *mut fpv_frame) -> fpv_result;
    fn fpv_set_view(view: fpv_view);
    fn fpv_rc_link_config_defaults(config: *mut fpv_rc_link_config);
    fn fpv_rc_link_set_config(config: *const fpv_rc_link_config) -> fpv_result;
    fn fpv_rc_link_get_config(config: *mut fpv_rc_link_config) -> fpv_result;
    fn fpv_sim_set_options(options: u32);
    fn fpv_sim_get_options() -> u32;
    fn fpv_input_get_status(status: *mut fpv_input_status) -> fpv_result;
    fn fpv_input_set_channels(channels: *const f32, count: u32);
    fn fpv_input_clear_channels();
    fn fpv_input_key(key: c_int, down: c_int);
    fn fpv_controls_set(controls: *const fpv_control_desc, count: u32) -> fpv_result;
    fn fpv_control_poll(id: u32, presses: *mut u32) -> c_int;
    fn fpv_texture_get(texture_id: u64, out: *mut fpv_texture) -> fpv_result;
    fn fpv_overlay_wants_input() -> c_int;
    fn fpv_overlay_wants_text() -> c_int;
    fn fpv_overlay_set_display(width: f32, height: f32, ui_scale: f32);
    fn fpv_overlay_mouse_move(x: f32, y: f32);
    fn fpv_overlay_mouse_button(button: c_int, down: c_int);
    fn fpv_overlay_mouse_wheel(dx: f32, dy: f32);
    fn fpv_overlay_text(utf8: *const c_char);
    fn fpv_overlay_set_action(id: u32, label: *const c_char);
    fn fpv_overlay_poll_action() -> u32;
    fn fpv_overlay_render(frame_dt: f32) -> *const fpv_draw_data;
    fn fpv_osd_draw_data(frame: *const fpv_frame, width: f32, height: f32, style: u32) -> *const fpv_draw_data;
    fn fpv_audio_configure(sample_rate: u32, channels: u32) -> fpv_result;
    fn fpv_audio_read(out: *mut f32, frames: u32) -> u32;
    fn fpv_audio_set_impact_sound(on: c_int);
    fn fpv_audio_set_listener(position: *const f32, rotation: *const f32);
    fn fpv_set_paused(paused: c_int);
    fn fpv_is_paused() -> c_int;
    fn fpv_input_mouse_look(dx: f32, dy: f32);
    fn fpv_record_host_data(tag: u32, data: *const c_void, size: u32) -> fpv_result;
    fn fpv_record_set_level(level: *const c_char);
    fn fpv_replay_host_data(recording: *mut c_void, time: f64, tag: u32, buffer: *mut c_void, capacity: u32) -> u32;
    fn fpv_replay_get_state(state: *mut fpv_replay_state) -> fpv_result;
    fn fpv_replay_set_paused(paused: c_int);
    fn fpv_replay_stop();
    #[cfg(feature = "debug-tools")]
    fn fpv_replay_play(path: *const c_char) -> fpv_result;
    #[cfg(feature = "debug-tools")]
    fn fpv_replay_ghost(path: *const c_char) -> fpv_result;
    #[cfg(feature = "debug-tools")]
    fn fpv_replay_set_speed(speed: f32);
    #[cfg(feature = "debug-tools")]
    fn fpv_replay_seek(time: f64);
    #[cfg(feature = "debug-tools")]
    fn fpv_replay_set_options(options: *const fpv_replay_options) -> fpv_result;
    #[cfg(feature = "debug-tools")]
    fn fpv_recording_count() -> u32;
    #[cfg(feature = "debug-tools")]
    fn fpv_recording_path(index: u32, out: *mut c_char, out_size: u32) -> fpv_result;
    fn fpv_preset_count() -> u32;
    fn fpv_preset_name(index: u32) -> *const c_char;
}

static API: OnceLock<Api> = OnceLock::new();

/// Loads libfpv.dll from `dir` (the mod's own folder). Call once.
pub fn load(dir: &std::path::Path) -> Result<&'static Api, String> {
    if let Some(api) = API.get() {
        return Ok(api);
    }
    let path = dir.join("libfpv.dll");
    if !path.exists() {
        return Err(format!("{} is missing", path.display()));
    }
    let api = load_from(&path)?;
    Ok(API.get_or_init(|| api))
}

/// libfpv.dll at `path`: loaded, its functions found, its ABI the mod's.
pub(crate) fn load_from(path: &std::path::Path) -> Result<Api, String> {
    let wide: Vec<u16> = path.as_os_str().encode_wide_z();
    // LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: libfpv.dll's own imports resolve from
    // its folder first.
    let module = unsafe {
        LoadLibraryExW(
            PCWSTR(wide.as_ptr()),
            None,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
    }
    .map_err(crate::log::err(format!("LoadLibraryExW({}) failed", path.display())))?;
    let api = unsafe { Api::resolve(module) }?;
    abi_matches(unsafe { (api.fpv_abi_version)() })?;
    Ok(api)
}

fn abi_matches(abi: u32) -> Result<(), String> {
    if abi != ABI_VERSION {
        return Err(format!("libfpv.dll ABI {abi}, the mod was built for {ABI_VERSION}"));
    }
    Ok(())
}

/// The loaded API, once `load` succeeded.
pub fn api() -> Option<&'static Api> {
    API.get()
}

/// The name of the device libfpv reads as the radio, while it reads one.
pub fn radio_device_name() -> Option<String> {
    #[cfg(test)]
    if let Some(radio) = tests::RADIO.get() {
        return radio();
    }
    radio_device_of(api()?)
}

/// The radio `api` reads, while libfpv runs and reads one.
fn radio_device_of(api: &Api) -> Option<String> {
    if unsafe { (api.fpv_is_initialized)() } == 0 {
        return None;
    }
    let mut st: fpv_input_status = unsafe { std::mem::zeroed() };
    st.struct_size = std::mem::size_of::<fpv_input_status>() as u32;
    if unsafe { (api.fpv_input_get_status)(&mut st) } != FPV_OK || st.source != FPV_INPUT_SOURCE_RADIO {
        return None;
    }
    Some(cstr(st.device_name.as_ptr()))
}

pub(crate) fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

pub fn last_error(api: &Api) -> String {
    cstr(unsafe { (api.fpv_last_error)() })
}

pub fn result_name(api: &Api, r: fpv_result) -> String {
    cstr(unsafe { (api.fpv_result_string)(r) })
}

trait EncodeWideZ {
    fn encode_wide_z(&self) -> Vec<u16>;
}

impl EncodeWideZ for std::ffi::OsStr {
    fn encode_wide_z(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().chain(std::iter::once(0)).collect()
    }
}

/// The struct sizes the mod assumes, compared against the C compiler's in
/// tools/check_layout.c. A build whose bindings differ from those sizes
/// doesn't compile (the assertion after `EXPECTED_SIZES`).
pub const fn layout_sizes() -> [(&'static str, usize); 16] {
    use std::mem::size_of;
    [
        ("fpv_global_config", size_of::<fpv_global_config>()),
        ("fpv_drone_desc", size_of::<fpv_drone_desc>()),
        ("fpv_camera", size_of::<fpv_camera>()),
        ("fpv_motor_state", size_of::<fpv_motor_state>()),
        ("fpv_impact", size_of::<fpv_impact>()),
        ("fpv_video_feed", size_of::<fpv_video_feed>()),
        ("fpv_ghost", size_of::<fpv_ghost>()),
        ("fpv_frame", size_of::<fpv_frame>()),
        ("fpv_draw_cmd", size_of::<fpv_draw_cmd>()),
        ("fpv_draw_list", size_of::<fpv_draw_list>()),
        ("fpv_control_desc", size_of::<fpv_control_desc>()),
        ("fpv_input_status", size_of::<fpv_input_status>()),
        ("fpv_raycast_hit_ex", size_of::<fpv_raycast_hit_ex>()),
        ("fpv_mesh", size_of::<fpv_mesh>()),
        ("fpv_transform", size_of::<fpv_transform>()),
        ("fpv_replay_state", size_of::<fpv_replay_state>()),
    ]
}

/// The sizes tools/check_layout.c printed for the 1.14.0 header (MSVC x64).
pub const EXPECTED_SIZES: [(&str, usize); 16] = [
    ("fpv_global_config", 104),
    ("fpv_drone_desc", 56),
    ("fpv_camera", 88),
    ("fpv_motor_state", 44),
    ("fpv_impact", 44),
    ("fpv_video_feed", 2680),
    ("fpv_ghost", 136),
    ("fpv_frame", 6200),
    ("fpv_draw_cmd", 40),
    ("fpv_draw_list", 48),
    ("fpv_control_desc", 40),
    ("fpv_input_status", 144),
    ("fpv_raycast_hit_ex", 60),
    ("fpv_mesh", 48),
    ("fpv_transform", 40),
    ("fpv_replay_state", 40),
];

const fn same_name(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// The bindings match libfpv.h's struct sizes, or the mod doesn't build.
const _: () = {
    let (got, want) = (layout_sizes(), EXPECTED_SIZES);
    let mut i = 0;
    while i < got.len() {
        assert!(same_name(got[i].0, want[i].0), "layout_sizes and EXPECTED_SIZES list the structs in another order");
        assert!(got[i].1 == want[i].1, "a libfpv struct's size differs from libfpv.h's (tools/check_layout.ps1)");
        i += 1;
    }
};

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn libfpv_is_loaded_from_the_mods_folder_or_not_at_all() {
        let dir = crate::testing::temp_dir("fpv-load");
        assert!(load(&dir).err().unwrap().ends_with("libfpv.dll is missing"));
        let k32 = unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(windows::core::w!("kernel32.dll")) }.unwrap();
        assert_eq!(unsafe { Api::resolve(k32) }.err().unwrap(), "libfpv.dll has no export fpv_abi_version");
        assert!(api().is_none() && radio_device_name().is_none());
    }

    unsafe extern "C" fn initialized() -> c_int {
        1
    }

    thread_local! {
        /// The radio another module's test has libfpv read.
        pub(crate) static RADIO: std::cell::Cell<Option<fn() -> Option<String>>> = const { std::cell::Cell::new(None) };
        /// What the fake `fpv_input_get_status` answers: result, source, name.
        static STATUS: std::cell::Cell<(fpv_result, c_int, &'static str)> = const { std::cell::Cell::new((FPV_OK, FPV_INPUT_SOURCE_RADIO, "")) };
    }

    unsafe extern "C" fn status(st: *mut fpv_input_status) -> fpv_result {
        let (r, source, name) = STATUS.with(|s| s.get());
        let st = unsafe { &mut *st };
        assert_eq!(st.struct_size as usize, std::mem::size_of::<fpv_input_status>(), "the caller sets the struct's size");
        st.source = source;
        for (d, c) in st.device_name.iter_mut().zip(name.bytes()) {
            *d = c as c_char;
        }
        r
    }

    #[test]
    fn the_radio_is_the_device_libfpv_reads_as_one() {
        let mut api = Api::stub();
        assert_eq!(radio_device_of(&api), None, "libfpv not initialized");
        api.fpv_is_initialized = initialized;
        api.fpv_input_get_status = status;
        STATUS.with(|s| s.set((FPV_OK, FPV_INPUT_SOURCE_RADIO, "Radiomaster Zorro Joystick")));
        assert_eq!(radio_device_of(&api).as_deref(), Some("Radiomaster Zorro Joystick"));
        for (r, source) in [(FPV_OK, FPV_INPUT_SOURCE_KEYBOARD), (FPV_OK, FPV_INPUT_SOURCE_GAMEPAD), (FPV_OK, FPV_INPUT_SOURCE_NONE), (-1, FPV_INPUT_SOURCE_RADIO)] {
            STATUS.with(|s| s.set((r, source, "Xbox Controller")));
            assert_eq!(radio_device_of(&api), None, "{r} {source}");
        }
    }

    #[test]
    fn the_release_libfpv_dll_has_every_function_the_mod_binds() {
        let dll = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("bin/libfpv-{VERSION_STRING}/libfpv.dll"));
        crate::testing::with_fetched(&dll, || {
            let api = load_from(&dll).unwrap();
            assert_eq!(cstr(unsafe { (api.fpv_version_string)() }), VERSION_STRING);
        });
        // A DLL without libfpv's functions.
        let kernel32 = std::path::Path::new(&std::env::var("SystemRoot").unwrap()).join("System32\\kernel32.dll");
        assert_eq!(load_from(&kernel32).err().as_deref(), Some("libfpv.dll has no export fpv_abi_version"));
    }

    #[test]
    fn a_libfpv_of_another_abi_is_not_taken() {
        use crate::testing::faults;
        unsafe extern "C" fn another_abi() -> u32 {
            ABI_VERSION + 1
        }
        // A DLL with all of its functions (any DLL: each lookup finds this
        // one), of a later version.
        let kernel32 = std::path::Path::new(&std::env::var("SystemRoot").unwrap()).join("System32\\kernel32.dll");
        let e = faults::all_answering("GetProcAddress", another_abi as *const () as usize, || load_from(&kernel32)).err();
        assert_eq!(e, abi_matches(ABI_VERSION + 1).err());
        assert!(e.is_some());
    }

    #[test]
    fn another_abi_is_refused() {
        assert!(abi_matches(ABI_VERSION).is_ok());
        assert_eq!(abi_matches(ABI_VERSION + 1).unwrap_err(), format!("libfpv.dll ABI {}, the mod was built for {ABI_VERSION}", ABI_VERSION + 1));
    }

    #[test]
    fn struct_layouts_match_the_header() {
        for ((name, size), (want_name, want)) in layout_sizes().iter().zip(EXPECTED_SIZES.iter()) {
            assert_eq!(name, want_name);
            assert_eq!(size, want, "{name}");
        }
        assert!(same_name("fpv_frame", "fpv_frame"));
        assert!(!same_name("fpv_frame", "fpv_frames") && !same_name("fpv_frame", "fpv_frane"));
    }

    #[test]
    fn the_libfpv_version_is_three_numbers() {
        let parts: Vec<&str> = VERSION_STRING.split('.').collect();
        assert_eq!(parts.len(), 3, "{VERSION_STRING}");
        assert!(parts.iter().all(|p| p.parse::<u32>().is_ok()), "{VERSION_STRING}");
    }

    #[test]
    fn wind_sources_are_36_bytes() {
        assert_eq!(std::mem::size_of::<fpv_wind_source>(), 36);
    }

    #[test]
    fn c_strings_read_up_to_their_nul() {
        assert_eq!(cstr(std::ptr::null()), "");
        assert_eq!(cstr(c"preset".as_ptr()), "preset");
        assert_eq!(cstr(c"".as_ptr()), "");
    }

    #[test]
    fn zeroed_frames_know_their_size() {
        let f = fpv_frame::zeroed();
        assert_eq!(f.struct_size as usize, std::mem::size_of::<fpv_frame>());
        assert_eq!(f.flags, 0);
    }

    #[test]
    fn arming_text_stops_at_the_nul() {
        let mut f = fpv_frame::zeroed();
        assert_eq!(f.arming_text(), "");
        for (i, c) in b"THROTTLE".iter().enumerate() {
            f.arming_disable_text[i] = *c as _;
        }
        assert_eq!(f.arming_text(), "THROTTLE");
    }

    #[test]
    fn the_stub_api_answers_ok_and_null() {
        let api = Api::stub();
        assert_eq!(unsafe { (api.fpv_abi_version)() }, 0);
        assert_eq!(result_name(&api, FPV_OK), "");
        assert_eq!(last_error(&api), "");
        assert_eq!(unsafe { (api.fpv_overlay_poll_action)() }, 0);
    }

    #[test]
    fn paths_become_nul_terminated_wide_strings() {
        let w = std::ffi::OsStr::new("ab").encode_wide_z();
        assert_eq!(w, vec![b'a' as u16, b'b' as u16, 0]);
    }

    #[test]
    fn f_keys_are_consecutive() {
        assert_eq!(FPV_KEY_F1 + 11, 284);
        assert!(FPV_KEY_LEFT > FPV_KEY_SPACE);
    }
}
