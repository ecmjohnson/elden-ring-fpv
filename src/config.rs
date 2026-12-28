//! libfpv_eldenring.ini next to the DLL: a few switches for development and
//! troubleshooting. Every key is optional; a missing file means defaults.
//! A switch is 1 or 0 (on/off, yes/no and true/false work too).
//!
//! ```ini
//! render = 1        ; 0 = no DirectX 12 hook (no OSD, overlay or lens)
//! probe = 0         ; debug-tools builds only: 1 = log the game's camera,
//!                   ; character and rays every 2 s (without it, the first 8 times)
//! collision_view =  ; debug-tools builds only: solid or xray = start with
//!                   ; libfpv's collision view on (F8 > Camera & sound)
//! lens = 1          ; 0 = no fisheye post-process (libfpv is told so)
//! video_feed = 1    ; 0 = don't draw the analog/digital video feed effects
//! audio = 1         ; 0 = no drone sound
//! carry_height = 1.0 ; metres from the character's feet to the drone while it is carried
//! force_block = 1   ; the player's current map block follows the drone (the game's
//!                   ; detailed collision streams around it; without it, collision
//!                   ; goes missing a few hundred metres from the launch tile)
//! mesh = 1          ; libfpv gets the game's collision meshes around the drone as
//!                   ; triangles, and rays only for the rest; 0 = rays for everything
//! unpin = 1         ; a drone pressed against a wall or a ceiling by its own
//!                   ; thrust is pushed off it (libfpv keeps the thrust of props
//!                   ; that face rock a few centimetres away)
//! ```

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct Config {
    pub render: bool,
    #[cfg(feature = "debug-tools")]
    pub probe: bool,
    /// libfpv's collision view at the start: "solid", "xray" or "" (off).
    #[cfg(feature = "debug-tools")]
    pub collision_view: String,
    pub lens: bool,
    pub video_feed: bool,
    pub audio: bool,
    pub carry_height: f32,
    pub carry_ground: bool,
    pub force_block: bool,
    pub mesh: bool,
    pub unpin: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            render: true,
            #[cfg(feature = "debug-tools")]
            probe: false,
            #[cfg(feature = "debug-tools")]
            collision_view: String::new(),
            lens: true,
            video_feed: true,
            audio: true,
            carry_height: 1.0,
            carry_ground: false,
            force_block: true,
            mesh: true,
            unpin: true,
        }
    }
}

static CONFIG: OnceLock<Config> = OnceLock::new();

/// Reads the ini in `dir` (the mod's folder) at boot; the settings for
/// the rest of the session.
pub fn load(dir: &Path) -> &'static Config {
    let _ = CONFIG.set(read(dir));
    get()
}

/// The ini in `dir`, or the defaults without one.
fn read(dir: &Path) -> Config {
    match std::fs::read(dir.join("libfpv_eldenring.ini")) {
        Ok(bytes) => parse(&text_of(&bytes)),
        Err(_) => Config::default(),
    }
}

/// A text file as whichever editor saved it: UTF-8 (with a byte order mark
/// or not), UTF-16, or Windows' own code page (its accents don't matter
/// here: they are only in comments).
fn text_of(bytes: &[u8]) -> String {
    if let Some(utf16) = bytes.strip_prefix(b"\xff\xfe") {
        let units: Vec<u16> = utf16.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).into_owned()
}

/// A switch's value: on or off, None when it is neither.
fn switch(v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" => Some(true),
        "false" | "off" | "no" => Some(false),
        v => v.parse::<i64>().ok().map(|n| n != 0),
    }
}

/// The carry height's range (m): past it a value is a mistake.
const CARRY_HEIGHTS: std::ops::RangeInclusive<f32> = 0.0..=50.0;

/// The ini's text: `key = value` lines, `;` comments, `#` comment lines and
/// `[sections]` ignored, keys in any case. Unknown keys and values that
/// don't read leave the defaults.
pub fn parse(text: &str) -> Config {
    let mut c = Config::default();
    let kv: HashMap<String, String> = text
        .lines()
        .map(|l| l.split(';').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty() && !l.starts_with('[') && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let flag = |k: &str, d: bool| kv.get(k).and_then(|v| switch(v)).unwrap_or(d);
    c.render = flag("render", c.render);
    #[cfg(feature = "debug-tools")]
    {
        c.probe = flag("probe", c.probe);
        if let Some(v) = kv.get("collision_view").map(|v| v.to_ascii_lowercase()).filter(|v| v == "solid" || v == "xray") {
            c.collision_view = v;
        }
    }
    c.lens = flag("lens", c.lens);
    c.video_feed = flag("video_feed", c.video_feed);
    c.audio = flag("audio", c.audio);
    c.carry_ground = flag("carry_ground", c.carry_ground);
    c.force_block = flag("force_block", c.force_block);
    c.mesh = flag("mesh", c.mesh);
    c.unpin = flag("unpin", c.unpin);
    if let Some(v) = kv.get("carry_height").and_then(|v| v.parse().ok()).filter(|v| CARRY_HEIGHTS.contains(v)) {
        c.carry_height = v;
    }
    c
}

pub fn get() -> &'static Config {
    #[cfg(test)]
    if let Some(c) = tests::SETTINGS.get() {
        return c;
    }
    CONFIG.get_or_init(Config::default)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    thread_local! {
        /// This test's settings (`with`), instead of the session's.
        pub(super) static SETTINGS: std::cell::Cell<Option<&'static Config>> = const { std::cell::Cell::new(None) };
    }

    /// Runs `f` with these settings in the ini.
    pub(crate) fn with<R>(ini: &str, f: impl FnOnce() -> R) -> R {
        struct Back;
        impl Drop for Back {
            fn drop(&mut self) {
                SETTINGS.set(None);
            }
        }
        SETTINGS.set(Some(Box::leak(Box::new(parse(ini)))));
        let _back = Back;
        f()
    }

    #[test]
    fn the_ini_is_read_once_from_the_mods_folder() {
        // No ini: the defaults (the other tests' settings too).
        let dir = crate::testing::temp_dir("config-load");
        assert!(read(&dir).audio);
        let c = load(&dir);
        std::fs::write(dir.join("libfpv_eldenring.ini"), "audio = 0\n").unwrap();
        assert!(!read(&dir).audio);
        assert!(std::ptr::eq(c, load(&dir)) && std::ptr::eq(c, get()), "read once");
    }

    #[test]
    fn an_empty_file_gives_the_defaults() {
        let c = parse("");
        let d = Config::default();
        assert_eq!((c.render, c.lens, c.video_feed, c.audio), (d.render, d.lens, d.video_feed, d.audio));
        assert_eq!((c.carry_ground, c.force_block, c.mesh, c.unpin), (false, true, true, true));
        assert_eq!(c.carry_height, 1.0);
    }

    #[test]
    fn every_key_is_read() {
        let c = parse("render = 0\nlens = 0\nvideo_feed = 0\naudio = 0\ncarry_height = 2.5\ncarry_ground = 1\nforce_block = 0\nmesh = 0\nunpin = 0\n");
        assert!(!c.render && !c.lens && !c.video_feed && !c.audio);
        assert!(c.carry_ground && !c.force_block && !c.mesh && !c.unpin);
        assert_eq!(c.carry_height, 2.5);
    }

    #[test]
    fn comments_sections_and_case_are_ignored() {
        let c = parse("[libfpv]\n# lens = 0\n  LENS=0 ; trailing comment\nAudio = FALSE\n; audio = 1\n");
        assert!(!c.lens);
        assert!(!c.audio);
        assert!(c.render);
    }

    #[test]
    fn a_switch_is_on_with_yes_or_any_number_but_zero() {
        let c = parse("carry_ground = yes\nlens = false\nunpin = 2\n");
        assert!(c.carry_ground);
        assert!(!c.lens);
        assert!(c.unpin);
    }

    #[test]
    fn a_bad_number_keeps_the_default() {
        assert_eq!(parse("carry_height = high").carry_height, 1.0);
        assert_eq!(parse("carry_height = 0.4").carry_height, 0.4);
    }

    #[test]
    fn lines_without_a_value_and_unknown_keys_change_nothing() {
        let c = parse("render\nprobe_everything = 1\n= 0\n");
        assert!(c.render);
    }

    #[cfg(feature = "debug-tools")]
    #[test]
    fn probe_is_read_in_debug_builds() {
        assert!(parse("probe = 1").probe);
        assert!(!parse("").probe);
    }

    #[cfg(feature = "debug-tools")]
    #[test]
    fn the_collision_view_is_solid_xray_or_off() {
        assert_eq!(parse("collision_view = XRay").collision_view, "xray");
        assert_eq!(parse("collision_view = solid").collision_view, "solid");
        assert_eq!(parse("collision_view = 1").collision_view, "");
        assert_eq!(parse("").collision_view, "");
    }

    #[test]
    fn switches_read_the_usual_words_and_anything_else_keeps_the_default() {
        for off in ["0", "false", "FALSE", "off", "Off", "no"] {
            assert!(!parse(&format!("audio = {off}")).audio, "audio = {off}");
        }
        for on in ["1", "2", "true", "True", "on", "yes"] {
            assert!(parse(&format!("carry_ground = {on}")).carry_ground, "carry_ground = {on}");
        }
        for odd in ["", "maybe", "-", "1.5"] {
            let c = parse(&format!("audio = {odd}\ncarry_ground = {odd}"));
            assert!(c.audio && !c.carry_ground, "'{odd}' keeps both defaults");
        }
    }

    #[test]
    fn the_carry_height_is_a_sane_distance_or_the_default() {
        for (v, want) in [("0", 0.0), ("2.5", 2.5), ("-3", 1.0), ("inf", 1.0), ("NaN", 1.0), ("1e30", 1.0), ("high", 1.0)] {
            assert_eq!(parse(&format!("carry_height = {v}")).carry_height, want, "{v}");
        }
    }

    #[test]
    fn an_ini_from_any_editor_is_read() {
        let dir = crate::testing::temp_dir("config-encodings");
        let ini = dir.join("libfpv_eldenring.ini");
        // UTF-8 with a byte order mark, the setting on the first line.
        std::fs::write(&ini, b"\xef\xbb\xbfaudio = 0\r\nlens = 0\r\n").unwrap();
        let c = read(&dir);
        assert!(!c.audio && !c.lens, "UTF-8 with a mark");
        // Windows' own code page: an accent that is no UTF-8.
        std::fs::write(&ini, b"; le son \xe9teint\r\naudio = 0\r\n").unwrap();
        assert!(!read(&dir).audio, "ANSI");
        // Notepad's "Unicode": UTF-16.
        let utf16: Vec<u8> = "\u{feff}audio = 0\r\nlens = 0".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        std::fs::write(&ini, utf16).unwrap();
        let c = read(&dir);
        assert!(!c.audio && !c.lens, "UTF-16");
        // The last one of a setting written twice counts.
        assert!(!parse("audio = 1\naudio = 0").audio);
    }
}
