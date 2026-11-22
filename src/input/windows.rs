//! Windows: tablet touch through the Wacom driver's own touch interface (Wacom Feel
//! Multi-Touch, wacommt.dll, installed with the driver and loaded when CUT starts).
//!
//! While CUT would take the surface for itself (focused, and the surface used as a
//! tablet), it reads touch in "consumer" mode: only CUT gets the fingers, so they don't
//! also move the Windows pointer or make gestures. The rest of the time it only watches.
//! Fingers are turned into the same events the Linux reader sends.

use std::{
    collections::HashMap,
    ffi::c_void,
    sync::{atomic::Ordering::Relaxed, Arc, Mutex, OnceLock},
    time::{Duration, SystemTime},
};

use winit::event_loop::EventLoopProxy;

use super::{micros, InEvent, Kind, Status};
use crate::devices::{Class, DevInfo};

const API_VERSION: i32 = 4;
const SUCCESS: i32 = 0;
/// Processing modes: consumer (only CUT gets the fingers) and observer (everyone does).
const CONSUMER: i32 = 0;
const OBSERVER: i32 = 1;
/// Finger states.
const DOWN: i32 = 1;
const HOLD: i32 = 2;
/// Wacom's USB vendor id, so a surface's setup is saved like on Linux.
const WACOM: u16 = 0x056a;

#[repr(C)]
#[derive(Clone, Copy)]
struct Capability {
    version: i32,
    device_id: i32,
    kind: i32,
    logical_origin_x: f32,
    logical_origin_y: f32,
    logical_width: f32,
    logical_height: f32,
    /// Millimetres.
    physical_x: f32,
    physical_y: f32,
    reported_x: i32,
    reported_y: i32,
    scan_x: i32,
    scan_y: i32,
    finger_max: i32,
    blob_max: i32,
    blob_points_max: i32,
    flags: i32,
}

#[repr(C)]
struct Finger {
    id: i32,
    /// On a tablet without a screen: 0..1 across the surface.
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    sensitivity: u16,
    orientation: f32,
    confidence: bool,
    state: i32,
}

#[repr(C)]
struct FingerCollection {
    version: i32,
    device_id: i32,
    frame: i32,
    count: i32,
    fingers: *const Finger,
}

type AttachCb = extern "C" fn(Capability, *mut c_void);
type DetachCb = extern "C" fn(i32, *mut c_void);
type FingerCb = extern "C" fn(*const FingerCollection, *mut c_void) -> i32;

struct Api {
    get_ids: extern "C" fn(*mut i32, usize) -> i32,
    get_caps: extern "C" fn(i32, *mut Capability) -> i32,
    register: extern "C" fn(i32, *const c_void, i32, FingerCb, *mut c_void) -> i32,
    unregister: extern "C" fn(i32, *const c_void, i32, *mut c_void) -> i32,
}

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryA(name: *const u8) -> *mut c_void;
    fn GetProcAddress(lib: *mut c_void, name: *const u8) -> *mut c_void;
}

/// One touch surface: what its fingers are doing, and how CUT is reading it.
struct Surface {
    info: DevInfo,
    caps: Capability,
    /// The mode it's registered in, if it is.
    mode: Option<i32>,
    /// The last mode asked for, so a refusal isn't retried every poll.
    tried: Option<i32>,
    holding: bool,
    held_ids: Vec<i32>,
}

struct State {
    proxy: EventLoopProxy<InEvent>,
    surfaces: Mutex<HashMap<i32, Surface>>,
    api: Api,
}

static STATE: OnceLock<State> = OnceLock::new();

/// How often the reader checks whether CUT wants the surface for itself.
const POLL: Duration = Duration::from_millis(30);

/// `_status.touch` stays off: it means a touchpad is read directly, which Windows never does.
pub fn start(proxy: EventLoopProxy<InEvent>, _status: Arc<Status>) -> (Vec<String>, usize) {
    let api = match load() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("wacom touch: {e}");
            return (Vec::new(), 0);
        }
    };
    if STATE.set(State { proxy, surfaces: Mutex::default(), api }).is_err() {
        return (Vec::new(), 0);
    }
    let st = STATE.get().unwrap();
    let mut ids = [0i32; 16];
    let n = (st.api.get_ids)(ids.as_mut_ptr(), ids.len()).clamp(0, ids.len() as i32) as usize;
    let mut found = Vec::new();
    for &id in &ids[..n] {
        let mut caps: Capability = unsafe { std::mem::zeroed() };
        if (st.api.get_caps)(id, &mut caps) == SUCCESS {
            found.push(format!("touch: {}", add(st, caps)));
        }
    }
    if n == 0 {
        eprintln!("wacom touch: driver found, no touch tablet attached yet");
    }
    std::thread::spawn(|| loop {
        std::thread::sleep(POLL);
        sync(STATE.get().unwrap());
    });
    sync(st);
    (found, 0)
}

/// Loads wacommt.dll and starts it. Fails when the Wacom driver isn't installed.
fn load() -> Result<Api, String> {
    // SAFETY: the names are NUL-terminated, and each function's type is the one in Wacom's
    // header (WacomMultiTouch.h, API version 4).
    unsafe {
        let lib = LoadLibraryA(b"wacommt.dll\0".as_ptr());
        if lib.is_null() {
            return Err("no Wacom driver (wacommt.dll not found); install it from wacom.com for tablet touch".into());
        }
        let f = |name: &[u8]| {
            let p = GetProcAddress(lib, name.as_ptr());
            if p.is_null() {
                Err(format!("wacommt.dll has no {}", String::from_utf8_lossy(&name[..name.len() - 1])))
            } else {
                Ok(p)
            }
        };
        let init: extern "C" fn(i32) -> i32 = std::mem::transmute(f(b"WacomMTInitialize\0")?);
        let on_attach: extern "C" fn(AttachCb, *mut c_void) -> i32 = std::mem::transmute(f(b"WacomMTRegisterAttachCallback\0")?);
        let on_detach: extern "C" fn(DetachCb, *mut c_void) -> i32 = std::mem::transmute(f(b"WacomMTRegisterDetachCallback\0")?);
        let api = Api {
            get_ids: std::mem::transmute(f(b"WacomMTGetAttachedDeviceIDs\0")?),
            get_caps: std::mem::transmute(f(b"WacomMTGetDeviceCapabilities\0")?),
            register: std::mem::transmute(f(b"WacomMTRegisterFingerReadCallback\0")?),
            unregister: std::mem::transmute(f(b"WacomMTUnRegisterFingerReadCallback\0")?),
        };
        let r = init(API_VERSION);
        if r != SUCCESS {
            return Err(match r {
                1 => "the Wacom driver isn't running".into(),
                2 | 3 => "the Wacom driver is too old for its touch interface; update it from wacom.com".into(),
                _ => format!("couldn't start the Wacom touch interface (error {r})"),
            });
        }
        on_attach(attached, std::ptr::null_mut());
        on_detach(detached, std::ptr::null_mut());
        Ok(api)
    }
}

fn inst(id: i32) -> Arc<str> {
    format!("wacom-touch-{id}").into()
}

/// A surface turned up: tell the app, and read it from the next sync.
fn add(st: &State, caps: Capability) -> String {
    let name = format!("Wacom touch ({:.0} x {:.0} mm)", caps.physical_x, caps.physical_y);
    let info = DevInfo {
        inst: inst(caps.device_id),
        id: format!("{WACOM:04x}:touch:{:.0}x{:.0}", caps.physical_x, caps.physical_y),
        name: name.clone(),
        class: Class::Touch(Kind::TabletTouch),
        readable: true,
        vendor: WACOM,
        product: 0,
        ranges: HashMap::new(),
        grab: Default::default(),
        forward: Default::default(),
    };
    eprintln!("wacom touch: {name}, up to {} fingers", caps.finger_max);
    let _ = st.proxy.send_event(InEvent::Device(info.clone()));
    st.surfaces.lock().unwrap().insert(caps.device_id, Surface { info, caps, mode: None, tried: None, holding: false, held_ids: Vec::new() });
    name
}

extern "C" fn attached(caps: Capability, _: *mut c_void) {
    if let Some(st) = STATE.get() {
        if !st.surfaces.lock().unwrap().contains_key(&caps.device_id) {
            add(st, caps);
        }
    }
}

extern "C" fn detached(id: i32, _: *mut c_void) {
    if let Some(st) = STATE.get() {
        if let Some(s) = st.surfaces.lock().unwrap().remove(&id) {
            let _ = st.proxy.send_event(InEvent::Gone(s.info.inst.clone()));
        }
    }
}

/// Reads each surface in the mode the app wants: consumer while it would take the
/// surface from the desktop, observer otherwise.
fn sync(st: &State) {
    // (device, mode it's in, mode wanted, name). The driver is called with the lock let
    // go: the finger callback takes it too, and the driver may wait for that callback.
    let changes: Vec<(i32, Option<i32>, i32, String)> = st
        .surfaces
        .lock()
        .unwrap()
        .iter()
        .map(|(&id, s)| (id, s.mode, if s.info.grab.load(Relaxed) { CONSUMER } else { OBSERVER }, s.info.name.clone()))
        .filter(|&(_, have, want, _)| have != Some(want))
        .collect();
    let mut surfaces = st.surfaces.lock().unwrap();
    let changes: Vec<_> = changes
        .into_iter()
        .filter(|&(id, _, want, _)| surfaces.get_mut(&id).is_some_and(|s| s.tried.replace(want) != Some(want)))
        .collect();
    drop(surfaces);
    for (id, have, want, name) in changes {
        // The device id rides along as the callback's user data.
        let user = id as isize as *mut c_void;
        if let Some(m) = have {
            (st.api.unregister)(id, std::ptr::null(), m, user);
        }
        let r = (st.api.register)(id, std::ptr::null(), want, fingers, user);
        if r != SUCCESS {
            eprintln!("wacom touch: couldn't read {name} (error {r})");
        }
        let mut surfaces = st.surfaces.lock().unwrap();
        if let Some(s) = surfaces.get_mut(&id) {
            s.mode = (r == SUCCESS).then_some(want);
        }
        if r == SUCCESS {
            eprintln!("wacom touch: {name} {}", if want == CONSUMER { "taken (only CUT gets it)" } else { "shared with Windows" });
        }
    }
}

/// A position on the surface in millimetres from its centre, y down.
fn mm(c: &Capability, x: f32, y: f32) -> (f64, f64) {
    // Tablets without a screen report 0..1 across the surface; anything else is in the
    // surface's logical units.
    let (fx, fy) = if x.abs() <= 1.5 && y.abs() <= 1.5 {
        (x as f64, y as f64)
    } else {
        (
            (x - c.logical_origin_x) as f64 / c.logical_width.max(1.0) as f64,
            (y - c.logical_origin_y) as f64 / c.logical_height.max(1.0) as f64,
        )
    };
    ((fx - 0.5) * c.physical_x as f64, (fy - 0.5) * c.physical_y as f64)
}

/// One frame of fingers from the driver (on its own thread).
extern "C" fn fingers(packet: *const FingerCollection, user: *mut c_void) -> i32 {
    let Some(st) = STATE.get() else { return 0 };
    if packet.is_null() {
        return 0;
    }
    let t = micros(SystemTime::now());
    // SAFETY: the driver hands a valid collection of `count` fingers for this call.
    let p = unsafe { &*packet };
    let list: &[Finger] = if p.fingers.is_null() || p.count <= 0 { &[] } else { unsafe { std::slice::from_raw_parts(p.fingers, p.count as usize) } };
    let id = user as isize as i32;
    let mut surfaces = st.surfaces.lock().unwrap();
    let Some(s) = surfaces.get_mut(&id) else { return 0 };
    let (mut sx, mut sy, mut ids) = (0.0, 0.0, Vec::new());
    for f in list.iter().filter(|f| f.state == DOWN || f.state == HOLD) {
        let (x, y) = mm(&s.caps, f.x, f.y);
        sx += x;
        sy += y;
        ids.push(f.id);
    }
    ids.sort_unstable();
    let n = ids.len();
    let (dev, kind) = (s.info.inst.clone(), Kind::TabletTouch);
    // As on Linux: any finger holds the record, and once holding, any finger keeps the
    // hold; adding or lifting a finger carries on from the new spot without a jump.
    let msg = if n > 0 {
        let (x, y, fingers) = (sx / n as f64, sy / n as f64, n.min(255) as u8);
        if !s.holding {
            s.holding = true;
            s.held_ids = ids;
            Some(InEvent::Down { dev, kind, t, x, y, fingers })
        } else if ids != s.held_ids {
            s.held_ids = ids;
            Some(InEvent::Anchor { dev, kind, x, y, fingers })
        } else {
            Some(InEvent::Move { dev, kind, t, x, y, fingers })
        }
    } else if s.holding {
        s.holding = false;
        Some(InEvent::Up { dev, kind })
    } else {
        None
    };
    drop(surfaces);
    if let Some(m) = msg {
        let _ = st.proxy.send_event(m);
    }
    0
}
