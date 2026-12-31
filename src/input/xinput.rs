//! Windows: Xbox controllers (and pads that work like them) through XInput, which comes
//! with Windows. Each pad is presented the way Linux presents it, with the same button and
//! axis numbers as Linux's Xbox driver, so it is set up from File > Devices like any other
//! device.

use std::{
    collections::HashMap,
    ffi::c_void,
    sync::atomic::Ordering::Relaxed,
    time::{Duration, Instant, SystemTime},
};

use winit::event_loop::EventLoopProxy;

use super::{micros, InEvent};
use crate::devices::{Class, Ctl, DevInfo};

/// Microsoft's USB vendor id; XInput doesn't say which model a pad is.
const MICROSOFT: u16 = 0x045e;
/// How often connected pads are read. Wireless pads report about every 8 ms, wired ones
/// every 4 ms or faster.
const POLL: Duration = Duration::from_millis(2);
/// Asking about an empty slot is slow, so they're only checked this often.
const LOOK_FOR_NEW: Duration = Duration::from_secs(1);
/// Stick changes smaller than this are noise, like the fuzz Linux's Xbox driver sets.
const FUZZ: i32 = 16;

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
struct Gamepad {
    buttons: u16,
    left_trigger: u8,
    right_trigger: u8,
    thumb_lx: i16,
    thumb_ly: i16,
    thumb_rx: i16,
    thumb_ry: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PadState {
    packet: u32,
    pad: Gamepad,
}

type GetState = unsafe extern "system" fn(u32, *mut PadState) -> u32;

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryA(name: *const u8) -> *mut c_void;
    fn GetProcAddress(lib: *mut c_void, name: *const u8) -> *mut c_void;
}

/// XInput's button bits and the Linux button codes they become (BTN_SOUTH and so on).
/// The D-pad is sent as the hat axes below, like Linux.
const BUTTONS: [(u16, u16); 10] = [
    (0x1000, 304), // A
    (0x2000, 305), // B
    (0x4000, 307), // X
    (0x8000, 308), // Y
    (0x0100, 310), // LB
    (0x0200, 311), // RB
    (0x0020, 314), // Back / View
    (0x0010, 315), // Start / Menu
    (0x0040, 317), // left stick click
    (0x0080, 318), // right stick click
];

/// The Linux axis codes used: sticks, triggers and the D-pad as a hat.
const LX: u16 = 0;
const LY: u16 = 1;
const LT: u16 = 2;
const RX: u16 = 3;
const RY: u16 = 4;
const RT: u16 = 5;
const HAT_X: u16 = 16;
const HAT_Y: u16 = 17;

/// A pad's controls as Linux reports them: buttons pressed, then axis values.
fn controls(p: &Gamepad) -> (Vec<(u16, i32)>, [(u16, i32); 8]) {
    let keys = BUTTONS.iter().map(|&(bit, code)| (code, (p.buttons & bit != 0) as i32)).collect();
    let b = |bit: u16| (p.buttons & bit != 0) as i32;
    // Linux's sticks point y down; XInput's point y up.
    let flip = |v: i16| -(v as i32) - 1;
    let axes = [
        (LX, p.thumb_lx as i32),
        (LY, flip(p.thumb_ly)),
        (LT, p.left_trigger as i32),
        (RX, p.thumb_rx as i32),
        (RY, flip(p.thumb_ry)),
        (RT, p.right_trigger as i32),
        (HAT_X, b(0x0008) - b(0x0004)), // right - left
        (HAT_Y, b(0x0002) - b(0x0001)), // down - up
    ];
    (keys, axes)
}

fn ranges() -> HashMap<u16, (i32, i32)> {
    let stick = (-32768, 32767);
    HashMap::from([(LX, stick), (LY, stick), (RX, stick), (RY, stick), (LT, (0, 255)), (RT, (0, 255)), (HAT_X, (-1, 1)), (HAT_Y, (-1, 1))])
}

fn load() -> Option<GetState> {
    // xinput1_4 comes with Windows 8 and later; 9_1_0 with every version since Vista.
    for name in [&b"xinput1_4.dll\0"[..], b"xinput9_1_0.dll\0"] {
        // SAFETY: NUL-terminated names; XInputGetState has this signature in every version.
        unsafe {
            let lib = LoadLibraryA(name.as_ptr());
            if lib.is_null() {
                continue;
            }
            let f = GetProcAddress(lib, b"XInputGetState\0".as_ptr());
            if !f.is_null() {
                return Some(std::mem::transmute::<*mut c_void, GetState>(f));
            }
        }
    }
    None
}

/// One connected pad: what the app last heard from it.
struct Pad {
    info: DevInfo,
    packet: u32,
    last: Gamepad,
    axes: [i32; 8],
}

pub fn start(proxy: EventLoopProxy<InEvent>) {
    let Some(get) = load() else {
        eprintln!("gamepads: XInput not found");
        return;
    };
    std::thread::spawn(move || run(get, proxy));
}

fn run(get: GetState, proxy: EventLoopProxy<InEvent>) {
    let mut pads: [Option<Pad>; 4] = Default::default();
    let mut looked = None::<Instant>;
    loop {
        let look = looked.is_none_or(|t| t.elapsed() >= LOOK_FOR_NEW);
        if look {
            looked = Some(Instant::now());
        }
        for slot in 0..4u32 {
            let i = slot as usize;
            if pads[i].is_none() && !look {
                continue;
            }
            let mut st = PadState::default();
            // SAFETY: slot is 0..4 and st is a valid XINPUT_STATE.
            let ok = unsafe { get(slot, &mut st) } == 0;
            match (&mut pads[i], ok) {
                (None, true) => {
                    let pad = connect(slot, &st, &proxy);
                    pads[i] = Some(pad);
                }
                (Some(p), false) => {
                    eprintln!("gamepads: {} unplugged", p.info.name);
                    if proxy.send_event(InEvent::Gone(p.info.inst.clone())).is_err() {
                        return;
                    }
                    pads[i] = None;
                }
                (Some(p), true) if st.packet != p.packet => {
                    if !changed(p, &st, &proxy) {
                        return;
                    }
                }
                _ => {}
            }
        }
        std::thread::sleep(POLL);
    }
}

fn connect(slot: u32, st: &PadState, proxy: &EventLoopProxy<InEvent>) -> Pad {
    let name = format!("Xbox controller {}", slot + 1);
    let info = DevInfo {
        inst: format!("xinput-{slot}").into(),
        // Every XInput pad looks the same to CUT, so one setup serves them all.
        id: format!("{MICROSOFT:04x}:xinput Xbox controller"),
        name: name.clone(),
        class: Class::Controls,
        readable: true,
        vendor: MICROSOFT,
        product: 0,
        ranges: ranges(),
        grab: Default::default(),
        forward: Default::default(),
    };
    eprintln!("gamepads: {name} connected");
    let _ = proxy.send_event(InEvent::Device(info.clone()));
    let (_, axes) = controls(&st.pad);
    Pad { info, packet: st.packet, last: st.pad, axes: axes.map(|(_, v)| v) }
}

/// Sends what changed since the last read. False once the app has gone.
fn changed(p: &mut Pad, st: &PadState, proxy: &EventLoopProxy<InEvent>) -> bool {
    p.packet = st.packet;
    let (old_keys, _) = controls(&p.last);
    let (keys, axes) = controls(&st.pad);
    p.last = st.pad;
    if !p.info.forward.load(Relaxed) {
        p.axes = axes.map(|(_, v)| v);
        return true;
    }
    let t = micros(SystemTime::now());
    let dev = &p.info.inst;
    let mut out = Vec::new();
    for ((code, v), (_, was)) in keys.iter().zip(&old_keys) {
        if v != was {
            out.push(InEvent::Control { dev: dev.clone(), ctl: Ctl::Key(*code), value: *v, t });
        }
    }
    for (i, &(code, v)) in axes.iter().enumerate() {
        let fuzz = if matches!(code, LX | LY | RX | RY) { FUZZ } else { 0 };
        // A stick let go springs back to the middle: always pass that on exactly.
        if (v - p.axes[i]).abs() > fuzz || (v != p.axes[i] && v.abs() <= fuzz) {
            p.axes[i] = v;
            out.push(InEvent::Control { dev: dev.clone(), ctl: Ctl::Abs(code), value: v, t });
        }
    }
    out.into_iter().all(|m| proxy.send_event(m).is_ok())
}

/// Names for the pad's controls in File > Devices (Linux gets them from the kernel).
pub fn label(ctl: Ctl) -> Option<&'static str> {
    Some(match ctl {
        Ctl::Key(304) => "button A",
        Ctl::Key(305) => "button B",
        Ctl::Key(307) => "button X",
        Ctl::Key(308) => "button Y",
        Ctl::Key(310) => "left bumper",
        Ctl::Key(311) => "right bumper",
        Ctl::Key(314) => "View button",
        Ctl::Key(315) => "Menu button",
        Ctl::Key(317) => "left stick click",
        Ctl::Key(318) => "right stick click",
        Ctl::Abs(LX) => "left stick across",
        Ctl::Abs(LY) => "left stick up/down",
        Ctl::Abs(LT) => "left trigger",
        Ctl::Abs(RX) => "right stick across",
        Ctl::Abs(RY) => "right stick up/down",
        Ctl::Abs(RT) => "right trigger",
        Ctl::Abs(HAT_X) => "D-pad left/right",
        Ctl::Abs(HAT_Y) => "D-pad up/down",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pad_reads_like_linux() {
        let p = Gamepad { buttons: 0x1000 | 0x0001 | 0x0008, left_trigger: 200, thumb_ly: 32767, thumb_rx: -32768, ..Default::default() };
        let (keys, axes) = controls(&p);
        assert!(keys.contains(&(304, 1)) && keys.contains(&(305, 0)));
        let a: HashMap<u16, i32> = axes.into_iter().collect();
        assert_eq!(a[&LY], -32768, "stick pushed up reads as the top, like Linux");
        assert_eq!(a[&RX], -32768);
        assert_eq!(a[&LT], 200);
        assert_eq!((a[&HAT_X], a[&HAT_Y]), (1, -1), "D-pad right and up");
        for (code, v) in a {
            let (lo, hi) = ranges()[&code];
            assert!((lo..=hi).contains(&v));
        }
    }
}
