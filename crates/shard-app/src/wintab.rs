//! Pen pressure from tablets driven through Wintab (the tablet driver's `Wintab32.dll`, used when Windows Ink is off):
//! a system context that the driver keeps moving the cursor with, read by polling its packet queue.

use std::ffi::c_void;

const WTI_DEFSYSCTX: u32 = 4;
const WTI_DEVICES: u32 = 100;
const DVC_NPRESSURE: u32 = 15;
const PK_TIME: u32 = 0x4;
const PK_BUTTONS: u32 = 0x40;
const PK_NORMAL_PRESSURE: u32 = 0x400;
const QUEUE: i32 = 128;

#[repr(C)]
struct LogContext {
    name: [u16; 40],
    options: u32,
    status: u32,
    locks: u32,
    msg_base: u32,
    device: u32,
    pkt_rate: u32,
    pkt_data: u32,
    pkt_mode: u32,
    move_mask: u32,
    btn_dn_mask: u32,
    btn_up_mask: u32,
    in_org: [i32; 3],
    in_ext: [i32; 3],
    out_org: [i32; 3],
    out_ext: [i32; 3],
    sens: [i32; 3],
    sys_mode: i32,
    sys_org: [i32; 2],
    sys_ext: [i32; 2],
    sys_sens: [i32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Axis {
    min: i32,
    max: i32,
    units: u32,
    resolution: i32,
}

/// A packet holds the fields of `PACKET_DATA`, in bit order.
const PACKET_DATA: u32 = PK_TIME | PK_BUTTONS | PK_NORMAL_PRESSURE;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Packet {
    time: u32,
    buttons: u32,
    pressure: u32,
}

type Info = unsafe extern "system" fn(u32, u32, *mut c_void) -> u32;
type Open = unsafe extern "system" fn(isize, *mut LogContext, i32) -> isize;
type Close = unsafe extern "system" fn(isize) -> i32;
type PacketsGet = unsafe extern "system" fn(isize, i32, *mut c_void) -> i32;
type QueueSizeSet = unsafe extern "system" fn(isize, i32) -> i32;

pub struct Wintab {
    _lib: libloading::Library,
    ctx: isize,
    close: Close,
    packets_get: PacketsGet,
    min: f32,
    max: f32,
    buf: Vec<Packet>,
}

impl Wintab {
    /// `None` when no Wintab driver is installed or it refuses a context for this window.
    pub fn open(hwnd: isize) -> Option<Self> {
        unsafe {
            let lib = libloading::Library::new("Wintab32.dll").ok()?;
            let info: Info = *lib.get(b"WTInfoW\0").ok()?;
            let open: Open = *lib.get(b"WTOpenW\0").ok()?;
            let close: Close = *lib.get(b"WTClose\0").ok()?;
            let packets_get: PacketsGet = *lib.get(b"WTPacketsGet\0").ok()?;
            let queue: Option<QueueSizeSet> = lib.get(b"WTQueueSizeSet\0").ok().map(|f| *f);
            if info(0, 0, std::ptr::null_mut()) == 0 {
                return None;
            }
            let mut lc: LogContext = std::mem::zeroed();
            if info(WTI_DEFSYSCTX, 0, &mut lc as *mut LogContext as *mut c_void) == 0 {
                return None;
            }
            for (d, c) in lc.name.iter_mut().zip("ShardStroke".encode_utf16()) {
                *d = c;
            }
            lc.pkt_data = PACKET_DATA;
            lc.pkt_mode = 0;
            lc.move_mask = PACKET_DATA;
            let mut axis = Axis::default();
            info(WTI_DEVICES, DVC_NPRESSURE, &mut axis as *mut Axis as *mut c_void);
            let ctx = open(hwnd, &mut lc, 1);
            if ctx == 0 {
                return None;
            }
            if let Some(q) = queue {
                q(ctx, QUEUE);
            }
            Some(Self {
                _lib: lib,
                ctx,
                close,
                packets_get,
                min: axis.min as f32,
                max: (axis.max - axis.min).max(1) as f32,
                buf: vec![Packet::default(); QUEUE as usize],
            })
        }
    }

    /// Pressure (0..1) of the newest packet since the last call; `None` when the pen sent nothing lately (a mouse is
    /// used: packets left in the queue from a pen hovering earlier do not count).
    pub fn poll(&mut self) -> Option<f32> {
        let n = unsafe { (self.packets_get)(self.ctx, QUEUE, self.buf.as_mut_ptr() as *mut c_void) };
        let last = self.buf[..n.clamp(0, QUEUE) as usize].last()?;
        if now_ms().wrapping_sub(last.time) > 250 {
            return None;
        }
        Some(((last.pressure as f32 - self.min) / self.max).clamp(0.0, 1.0))
    }

    pub fn levels(&self) -> u32 {
        self.max as u32 + 1
    }
}

impl Drop for Wintab {
    fn drop(&mut self) {
        unsafe {
            (self.close)(self.ctx);
        }
    }
}

/// Packet times are the system's millisecond tick.
fn now_ms() -> u32 {
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::SystemInformation::GetTickCount()
    }
    #[cfg(not(windows))]
    0
}
