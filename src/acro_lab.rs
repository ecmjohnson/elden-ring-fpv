//! The test scripts' acrobat (`acro.rs`) flown in the real libfpv without the
//! game. Experiments, run by hand (debug-tools, `bin\` fetched):
//!
//! ```powershell
//! cargo test --release --features debug-tools --lib -- acro_lab::sticks --exact --ignored --nocapture
//! ```

use std::ffi::{CStr, CString, c_char};

use glam::{Quat, Vec3};

use crate::acro::{Carrier, Drone, Gate, Pilot, Steering};
use crate::collision_lab::{LOADED, Lab, MOD, boxed, start};
use crate::testing::set_world;

const DT: f32 = 1.0 / 60.0;

fn cli(commands: &str) -> String {
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::core::{s, w};
    let f: unsafe extern "C" fn(*const c_char, *mut *const c_char) -> i32 =
        unsafe { std::mem::transmute(GetProcAddress(GetModuleHandleW(w!("libfpv.dll")).unwrap(), s!("fpv_cli_exec")).unwrap()) };
    let c = CString::new(commands).unwrap();
    let mut out = std::ptr::null();
    let r = unsafe { f(c.as_ptr(), &mut out) };
    if out.is_null() { format!("({r})") } else { unsafe { CStr::from_ptr(out) }.to_string_lossy().into_owned() }
}

fn body_rates(l: &Lab) -> Vec3 {
    let q = Quat::from_array(l.frame.rotation);
    (q.inverse() * Vec3::from_array(l.frame.angular_velocity)).to_array().map(f32::to_degrees).into()
}

/// High up, upright, at rest.
fn high(l: &mut Lab) {
    l.put(Vec3::new(0.0, 900.0, 0.0), Quat::IDENTITY);
    for _ in 0..3 {
        l.frame([0.0, 0.0, -0.5, 0.0], true, false, false);
    }
}

/// `cruise`: whether the drone gets to the speeds it is asked for.
#[test]
#[ignore = "an experiment, run by hand"]
fn steering() {
    let _g = crate::testing::globals();
    let (mut l, _) = start();
    l.world(&boxed(Vec3::new(-40.0, -1.0, -40.0), Vec3::new(40.0, 0.0, 40.0)), MOD);
    l.create(None);
    assert!(l.arm(), "{}", l.frame.arming_text());
    high(&mut l);
    let mut s = Steering::default();
    for (want, secs) in [
        (Vec3::new(0.0, 0.0, 24.0), 8),
        (Vec3::new(0.0, 9.0, 22.0), 6),
        (Vec3::new(0.0, -11.0, 24.0), 8),
        (Vec3::new(17.0, 0.0, 17.0), 6),
        (Vec3::new(0.0, 11.0, 5.0), 6),
        (Vec3::new(0.0, 0.0, 0.0), 6),
    ] {
        (s.speed, s.view) = (want, want.with_y(0.0).normalize_or(Vec3::Z));
        for k in 0..secs * 60 {
            let q = Quat::from_array(l.frame.rotation);
            let uptilt = (q.inverse() * Vec3::from_array(l.frame.camera.forward)).y.clamp(-1.0, 1.0).asin();
            let d = Drone { pos: Vec3::from_array(l.frame.position), vel: Vec3::from_array(l.frame.velocity), rot: q, uptilt };
            let sticks = s.sticks(&d, DT);
            l.frame(sticks, true, false, false);
            if k % 60 == 59 {
                println!("want {want:.0?}: {:.1?}, y {:.0}, throttle {:.2}", d.vel, d.pos.y, sticks[2]);
            }
        }
    }
}

/// How the quad answers its sticks: the turn rates, how fast they come, the
/// thrust and the drag. `acro.rs` has these numbers.
#[test]
#[ignore = "an experiment, run by hand"]
fn sticks() {
    let _g = crate::testing::globals();
    let (mut l, _) = start();
    l.world(&boxed(Vec3::new(-40.0, -1.0, -40.0), Vec3::new(40.0, 0.0, 40.0)), MOD);
    let preset = std::env::var("LAB_PRESET").ok();
    l.create(preset.as_deref());
    assert!(l.arm(), "{}", l.frame.arming_text());
    println!("{}", cli("get rates_type\nget roll_\nget pitch_\nget yaw_\nget thr_\nget throttle_limit\nget tpa").lines().filter(|x| x.contains(" = ")).collect::<Vec<_>>().join("; "));
    let (q, c) = (Quat::from_array(l.frame.rotation), Vec3::from_array(l.frame.camera.forward));
    println!("the camera looks {:.1} deg over the drone's nose, FOV {:.0}", (q.inverse() * c).y.asin().to_degrees(), l.frame.camera.fov_y_degrees);
    for (axis, name) in [(0, "roll"), (1, "pitch"), (3, "yaw")] {
        for s in [0.1f32, 0.25, 0.5, 0.75, 1.0, -0.5] {
            high(&mut l);
            let mut sticks = [0.0, 0.0, -0.4, 0.0];
            sticks[axis] = s;
            let mut w = Vec::new();
            for _ in 0..30 {
                l.frame(sticks, true, false, false);
                w.push(body_rates(&l));
            }
            let end = w[20..].iter().copied().sum::<Vec3>() / 10.0;
            let ax = if end.x.abs() > end.y.abs().max(end.z.abs()) { 0 } else if end.y.abs() > end.z.abs() { 1 } else { 2 };
            let up = w.iter().position(|v| v[ax] / end[ax] > 0.63).unwrap_or(99);
            println!("{name:5} {s:+.2}: body rates {end:6.0} deg/s, 63 % after {up} frames");
        }
    }
    // The same with the air coming down through the props (a climb) or up.
    for vy in [-12.0f32, -6.0, 6.0, 12.0, 18.0] {
        for t in [-0.8f32, -0.6, -0.4, -0.2, 0.0, 0.4, 1.0] {
            high(&mut l);
            for _ in 0..12 {
                unsafe { (l.api.fpv_drone_push)(l.drone, [0.0, vy, 0.0].as_ptr(), 1) };
                l.frame([0.0, 0.0, t, 0.0], true, false, false);
            }
            let v0 = l.frame.velocity[1];
            for _ in 0..3 {
                l.frame([0.0, 0.0, t, 0.0], true, false, false);
            }
            println!("climbing at {vy:3.0} m/s throttle {t:+.1}: up {:6.1} m/s2", (l.frame.velocity[1] - v0) / (3.0 * DT) + 9.81);
        }
    }
    for vx in [0.0f32, 12.0, 24.0] {
        for t in [-1.0f32, -0.8, -0.6, -0.4, -0.2, 0.0, 0.3, 0.6, 1.0] {
            high(&mut l);
            unsafe { (l.api.fpv_drone_push)(l.drone, [0.0, 0.0, vx].as_ptr(), 1) };
            for _ in 0..9 {
                l.frame([0.0, 0.0, t, 0.0], true, false, false);
            }
            let v0 = Vec3::from_array(l.frame.velocity);
            for _ in 0..6 {
                l.frame([0.0, 0.0, t, 0.0], true, false, false);
            }
            let a = (Vec3::from_array(l.frame.velocity) - v0) / (6.0 * DT);
            let q = Quat::from_array(l.frame.rotation);
            println!("at {vx:2.0} m/s throttle {t:+.1}: up {:6.1} m/s2, along {:6.1}, tilt {:.0} deg, battery {:.1} V", a.y + 9.81, a.z, (q * Vec3::Y).y.clamp(-1.0, 1.0).acos().to_degrees(), l.frame.battery.voltage);
        }
    }
    set_world(&[]);
}

fn gate(x: f32, y: f32, z: f32, speed: f32) -> Gate {
    Gate { at: Vec3::new(x, y, z), speed, ..Default::default() }
}

/// Flies `gates`; the drone's way (time, position, camera) if asked.
pub(crate) fn fly(l: &mut Lab, gates: &[Gate], mut each: impl FnMut(&Lab, &Pilot)) -> Pilot {
    let mut p = Pilot::new(gates).unwrap();
    let (at, rot) = p.start();
    l.put(at, rot);
    while !p.done() && p.t < 400.0 && l.armed() {
        let q = Quat::from_array(l.frame.rotation);
        let c = q.inverse() * Vec3::from_array(l.frame.camera.forward);
        let d = Drone { pos: l.pos(), vel: Vec3::from_array(l.frame.velocity), rot: q, uptilt: c.y.asin() };
        let (s, angle) = p.sticks(&d, DT);
        l.frame(s, true, angle, true);
        each(l, &p);
    }
    p
}

/// Made-up courses in the open: how near the drone keeps to the path.
#[test]
#[ignore = "an experiment, run by hand"]
fn courses() {
    let _g = crate::testing::globals();
    let (mut l, _) = start();
    l.world(&boxed(Vec3::new(-20.0, -1.0, -20.0), Vec3::new(20.0, 0.0, 20.0)), MOD);
    l.create(None);
    let only = std::env::var("LAB_ONLY").unwrap_or_default();
    assert!(l.arm(), "{}", l.frame.arming_text());
    let circle = |r: f32, v: f32| (0..=24).map(|i| i as f32 * std::f32::consts::TAU / 12.0).map(|a| gate(r * a.cos(), 30.0, r * a.sin(), v)).collect::<Vec<_>>();
    let looking = |mut g: Vec<Gate>| {
        g.iter_mut().for_each(|g| g.look = Some(Vec3::new(0.0, 30.0, 0.0)));
        g
    };
    let mut rolled = vec![gate(0.0, 60.0, -100.0, 18.0), gate(0.0, 60.0, 0.0, 18.0), gate(0.0, 60.0, 100.0, 18.0)];
    rolled[1].roll = 1.0;
    let loop_at = |r: f32, v: f32| {
        let mut g = vec![gate(0.0, 40.0, -60.0, v), gate(0.0, 40.0, -20.0, v)];
        g.extend((0..=8).map(|i| i as f32 * std::f32::consts::TAU / 8.0).map(|a| gate(i_drift(a), 40.0 + r * (1.0 - a.cos()), r * a.sin(), v)));
        g.extend([gate(2.0, 40.0, 25.0, v), gate(2.0, 40.0, 60.0, v)]);
        g
    };
    for (name, g) in [
        ("straight, 20 m/s", vec![gate(0.0, 30.0, -80.0, 20.0), gate(0.0, 30.0, 0.0, 20.0), gate(0.0, 30.0, 80.0, 20.0)]),
        ("circle r 20 at 15", circle(20.0, 15.0)),
        ("circle r 10 at 14", circle(10.0, 14.0)),
        ("orbit r 25 at 14, looking in", looking(circle(25.0, 14.0))),
        ("slalom, 8 m every 14 m, at 16", (0..14).map(|i| gate(if i % 2 == 0 { -4.0 } else { 4.0 }, 20.0, i as f32 * 14.0 - 90.0, 16.0)).collect()),
        ("a dive of 60 m, out level", vec![gate(0.0, 80.0, -60.0, 14.0), gate(0.0, 81.0, -25.0, 12.0), gate(0.0, 74.0, -8.0, 14.0), gate(0.0, 45.0, 0.0, 26.0), gate(0.0, 20.0, 5.0, 28.0), gate(0.0, 8.0, 25.0, 25.0), gate(0.0, 8.0, 90.0, 20.0)]),
        ("a roll at 18", rolled),
        ("a loop, r 6", loop_at(6.0, 15.0)),
    ] {
        if !name.contains(&only) {
            continue;
        }
        let (mut trail, mut hits) = (Vec::new(), 0);
        let mut n = 0;
        let p = fly(&mut l, &g, |l, p| {
            n += 1;
            hits += l.frame.impact_count;
            if n % 12 == 0 {
                let c = Vec3::from_array(l.frame.camera.forward);
                trail.push(format!("{:.1}/{:.0}/{:+.0}", p.off, Vec3::from_array(l.frame.velocity).length(), c.y.asin().to_degrees()));
            }
        });
        println!("{name:32} {:4.0} m in {:4.1} s (planned {:4.1}): at most {:.2} m off, {:.0} m/s, {hits} impacts", p.length(), p.t, p.seconds(), p.worst, p.fastest);
        if std::env::var("LAB_TRAIL").is_ok() {
            println!("   off/speed/camera pitch every 0.2 s: {}", trail.join(" "));
        }
    }
    set_world(&[]);
}

fn i_drift(a: f32) -> f32 {
    2.0 * a / std::f32::consts::TAU
}

/// Flies a plan's `gate` lines (the file `ROUTE_PLAN`) through the game's
/// walls (`ROUTE_MESH`, a `mesh-<n>.bin` of `set dump_mesh`), and writes the
/// drone's way to `ROUTE_OUT`: t, position, camera forward and up, speed,
/// metres off the path, hits, the four sticks, from the drone to its place.
#[test]
#[ignore = "an experiment, run by hand"]
fn route() {
    let _g = crate::testing::globals();
    let (Ok(plan), Ok(walls), Ok(out)) = (std::env::var("ROUTE_PLAN"), std::env::var("ROUTE_MESH"), std::env::var("ROUTE_OUT")) else { return };
    let mut gates = gates_of(&plan);
    // Well away from where the drone is armed.
    let by = Vec3::new(1000.0, 200.0, 0.0) - gates[0].at;
    let bytes = std::fs::read(walls).unwrap();
    let v: Vec<f32> = bytes.chunks_exact(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
    let mut tris: Vec<[Vec3; 3]> = v.chunks_exact(9).map(|t| [0, 3, 6].map(|i| Vec3::new(t[i], t[i + 1], t[i + 2]) + by)).collect();
    for g in &mut gates {
        g.at += by;
        g.look = g.look.map(|l| l + by);
    }
    let path: Vec<Vec3> = Pilot::new(&gates).unwrap().points(4.0).map(|p| p.0).collect();
    tris.retain(|t| {
        let (lo, hi) = (t[0].min(t[1]).min(t[2]), t[0].max(t[1]).max(t[2]));
        path.iter().any(|p| (p.clamp(lo, hi) - *p).length() < 12.0)
    });
    println!("{} triangles by the path", tris.len());
    tris.extend(boxed(Vec3::new(-3.0, -1.0, -13.0), Vec3::new(3.0, 0.0, -7.0)));
    let (mut l, _) = start();
    l.world(&tris, LOADED);
    l.create(None);
    assert!(l.arm(), "{}", l.frame.arming_text());
    let (mut hits, mut way) = (0, String::new());
    let p = fly(&mut l, &gates, |l, p| {
        if !l.armed() {
            println!("disarmed, not hit so far {hits}, at {:.1} s in m: {}", p.t, l.frame.arming_text());
        }
        if l.frame.impact_count > 0 && hits < 20 {
            println!("hit at {:.1} s, {:.1}", p.t, l.pos() - by);
        }
        hits += l.frame.impact_count;
        let (c, at) = (&l.frame.camera, l.pos() - by);
        let n = [p.t, at.x, at.y, at.z, c.forward[0], c.forward[1], c.forward[2], c.up[0], c.up[1], c.up[2], Vec3::from_array(l.frame.velocity).length(), p.off, hits as f32, l.frame.channels[0], l.frame.channels[1], l.frame.channels[2], l.frame.channels[3], p.gap.x, p.gap.y, p.gap.z];
        way += &(n.iter().map(|x| format!("{x:.4}")).collect::<Vec<_>>().join(",") + "\n");
    });
    std::fs::write(out, way).unwrap();
    println!("{:.0} m in {:.1} s (planned {:.1}): at most {:.2} m off, {:.0} m/s, {hits} hits; pushes up to {:.0} m/s2, down {:.0}", p.length(), p.t, p.seconds(), p.worst, p.fastest, p.hardest().0, p.hardest().1);
    set_world(&[]);
}

/// The `gate` lines of a test script.
fn gates_of(plan: &str) -> Vec<Gate> {
    let words = |l: &str| l.split(';').next().unwrap().split_whitespace().skip(1).map(str::to_string).collect::<Vec<_>>();
    let text = std::fs::read_to_string(plan).unwrap();
    text.lines()
        .map(words)
        .filter(|w| w.first().is_some_and(|c| c == "gate"))
        .map(|w| crate::autotest::gate(&w[1..].iter().map(|x| x.as_str()).collect::<Vec<_>>()))
        .collect()
}

/// A plan's path (`ROUTE_PLAN`) taken along by a body that walks as the
/// mausoleum does: 0.63 m/s, swaying 15 degrees to both sides and rocking.
#[test]
#[ignore = "an experiment, run by hand"]
fn carried() {
    let _g = crate::testing::globals();
    let Ok(plan) = std::env::var("ROUTE_PLAN") else { return };
    let (mut l, _) = start();
    l.world(&boxed(Vec3::new(-3.0, -1.0, -13.0), Vec3::new(3.0, 0.0, -7.0)), MOD);
    l.create(None);
    assert!(l.arm(), "{}", l.frame.arming_text());
    let body = |t: f32| {
        let at = Vec3::new(1000.0 - 0.42 * t, 200.0 + 0.9 * (t * 0.9).sin(), 0.47 * t + 0.6 * (t * 0.8).sin());
        (at, Quat::from_rotation_y((140.0 + 15.0 * (t * 0.75).sin()).to_radians()) * Quat::from_rotation_x(0.15 * (t * 0.9).cos()))
    };
    // Followed for 13 s before the flight, as in the plan.
    let mut c = Carrier::new(body(0.0).0, body(0.0).1);
    let mut t = 0.0;
    while t < 13.0 {
        t += DT;
        c.frame(body(t).0, body(t).1, DT);
    }
    let mut p = Pilot::new(&gates_of(&plan)).unwrap();
    let (at, rot) = p.start();
    l.put(c.place(at), c.turned() * rot);
    let (mut shake, mut was, mut n) = (0.0, Vec3::ZERO, 0);
    while !p.done() && p.t < 60.0 {
        t += DT;
        c.frame(body(t).0, body(t).1, DT);
        p.carrier = Some(c);
        let q = Quat::from_array(l.frame.rotation);
        let view = q.inverse() * Vec3::from_array(l.frame.camera.forward);
        let d = Drone { pos: l.pos(), vel: Vec3::from_array(l.frame.velocity), rot: q, uptilt: view.y.asin() };
        let (s, angle) = p.sticks(&d, DT);
        l.frame(s, true, angle, true);
        let w = body_rates(&l);
        shake += (w - was).length().min(200.0);
        (was, n) = (w, n + 1);
    }
    println!("{:.0} m in {:.1} s: at most {:.2} m off, {:.0} m/s, shake {:.1} deg/s a frame, heading {:.0}", p.length(), p.t, p.worst, p.fastest, shake / n as f32, (c.turned() * Vec3::Z).x.atan2((c.turned() * Vec3::Z).z).to_degrees());
    set_world(&[]);
}
