//! USB Type-2 ("H") protocol for Thermalright Frozen Warframe SE (0416:5302, PM=58).
//!
//! v0.3.0 upgrades:
//! - Persistent process-wide `libusb` context (never tears down/re-inits on USB reconnects)
//! - 16-URB Async Pipelined Bulk Transfer (`libusb_submit_transfer`) cutting 301x512B frame time
//!   from 50-450 ms down to ~10-20 ms steady even under heavy CPU load
//! - Automatic `libusb_clear_halt` recovery on transient pipe stalls

use libloading::Library;
use std::ffi::{c_int, c_long, c_uchar, c_uint, c_void};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const VID: u16 = 0x0416;
pub const PID: u16 = 0x5302;

pub const SCREEN_W: usize = 320;
pub const SCREEN_H: usize = 240;
pub const RGB888_LEN: usize = SCREEN_W * SCREEN_H * 3;
pub const RGB565_LEN: usize = SCREEN_W * SCREEN_H * 2; // 153,600 bytes

pub const TYPE2_MAGIC: [u8; 4] = [0xDA, 0xDB, 0xDC, 0xDD];
pub const CHUNK_SIZE: usize = 512;
pub const HEADER_SIZE: usize = 20;
pub const FRAME_PACKET_LEN: usize =
    (HEADER_SIZE + RGB565_LEN).div_ceil(CHUNK_SIZE) * CHUNK_SIZE; // 154,112 bytes (301 x 512)
const TOTAL_CHUNKS: usize = FRAME_PACKET_LEN / CHUNK_SIZE; // 301

const EP_OUT_DEFAULT: u8 = 0x02;
const EP_IN_DEFAULT: u8 = 0x81;
const LIBUSB_TRANSFER_TYPE_BULK: u8 = 2;
const PIPELINE_DEPTH: usize = 16;

#[derive(Debug, Clone)]
pub struct HandshakeInfo {
    pub pm: u8,
    pub sub: u8,
    #[allow(dead_code)]
    pub serial: String,
    pub width: usize,
    pub height: usize,
}

/// Build the 512-byte Type-2 handshake packet.
pub fn build_init_packet_type2() -> [u8; CHUNK_SIZE] {
    let mut pkt = [0u8; CHUNK_SIZE];
    pkt[0..4].copy_from_slice(&TYPE2_MAGIC);
    pkt[12] = 0x01;
    pkt
}

/// Validate a standard Type-2 handshake reply.
pub fn validate_response_type2(resp: &[u8], short_handshake: bool) -> bool {
    if resp.len() < 6 || resp[0..4] != TYPE2_MAGIC {
        return false;
    }
    if short_handshake {
        return true;
    }
    resp.len() >= 20 && resp[12] == 0x01
}

/// Parse PM, SUB, and optional 16-byte serial from Type-2 handshake reply.
pub fn parse_response_type2(resp: &[u8]) -> Option<HandshakeInfo> {
    if resp.len() < 6 {
        return None;
    }
    let sub = resp[4];
    let pm = resp[5];
    let serial = if resp.len() >= 36 && resp[16] == 0x10 {
        let mut s = String::with_capacity(32);
        for &b in &resp[20..36] {
            use std::fmt::Write;
            let _ = write!(&mut s, "{b:02X}");
        }
        s
    } else {
        String::new()
    };
    Some(HandshakeInfo {
        pm,
        sub,
        serial,
        width: SCREEN_W,
        height: SCREEN_H,
    })
}

/// Fill a pre-allocated 154,112-byte Type-2 frame buffer in place (zero allocation).
pub fn encode_frame_into(
    rgb888: &[u8],
    brightness: u8,
    user_rotation: u16,
    out_packet: &mut [u8; FRAME_PACKET_LEN],
) {
    debug_assert_eq!(rgb888.len(), RGB888_LEN);

    out_packet[0..4].copy_from_slice(&TYPE2_MAGIC);
    out_packet[4..6].copy_from_slice(&[0x02, 0x00]); // cmd_type = PICTURE
    out_packet[6..8].copy_from_slice(&[0x01, 0x00]); // mode = RGB565
    out_packet[8..10].copy_from_slice(&240u16.to_le_bytes());
    out_packet[10..12].copy_from_slice(&320u16.to_le_bytes());
    out_packet[12..16].copy_from_slice(&[0x02, 0x00, 0x00, 0x00]);
    out_packet[16..20].copy_from_slice(&(RGB565_LEN as u32).to_le_bytes());

    let br = brightness.min(100) as u32;
    let payload = &mut out_packet[HEADER_SIZE..HEADER_SIZE + RGB565_LEN];
    let rot = user_rotation % 360;
    let mut dst_idx = 0usize;

    for dy in 0..SCREEN_W {
        for dx in 0..SCREEN_H {
            let (sx, sy) = match rot {
                180 => (SCREEN_W - 1 - dy, dx),
                90 => {
                    let x = (dx * SCREEN_W) / SCREEN_H;
                    let y = (dy * SCREEN_H) / SCREEN_W;
                    (SCREEN_W - 1 - x, SCREEN_H - 1 - y)
                }
                270 => {
                    let x = (dx * SCREEN_W) / SCREEN_H;
                    let y = (dy * SCREEN_H) / SCREEN_W;
                    (x, y)
                }
                _ => (dy, SCREEN_H - 1 - dx), // 0° user + 90° CW wire
            };

            let s = (sy * SCREEN_W + sx) * 3;
            let (r, g, b) = if br == 100 {
                (rgb888[s] as u16, rgb888[s + 1] as u16, rgb888[s + 2] as u16)
            } else {
                (
                    ((rgb888[s] as u32 * br) / 100) as u16,
                    ((rgb888[s + 1] as u32 * br) / 100) as u16,
                    ((rgb888[s + 2] as u32 * br) / 100) as u16,
                )
            };

            let val: u16 = ((r & 0xF8) << 8) | ((g & 0xFC) << 3) | (b >> 3);
            payload[dst_idx] = (val & 0xFF) as u8;
            payload[dst_idx + 1] = (val >> 8) as u8;
            dst_idx += 2;
        }
    }

    out_packet[HEADER_SIZE + RGB565_LEN..].fill(0);
}

// ── Dynamic libusb-1.0.dll FFI (persistent context + async pipeline) ─────

#[repr(C)]
struct Timeval {
    tv_sec: c_long,
    tv_usec: c_long,
}

type LibusbTransferCb = unsafe extern "C" fn(*mut LibusbTransfer);

#[repr(C)]
struct LibusbTransfer {
    dev_handle: *mut c_void,
    flags: u8,
    endpoint: c_uchar,
    transfer_type: c_uchar,
    timeout: c_uint,
    status: c_int,
    length: c_int,
    actual_length: c_int,
    callback: Option<LibusbTransferCb>,
    user_data: *mut c_void,
    buffer: *mut c_uchar,
    num_iso_packets: c_int,
}

type LibusbInit = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type LibusbOpenVidPid = unsafe extern "C" fn(*mut c_void, u16, u16) -> *mut c_void;
type LibusbClose = unsafe extern "C" fn(*mut c_void);
type LibusbClaimInterface = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type LibusbReleaseInterface = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type LibusbClearHalt = unsafe extern "C" fn(*mut c_void, c_uchar) -> c_int;
type LibusbBulkTransfer = unsafe extern "C" fn(
    *mut c_void,
    c_uchar,
    *mut c_uchar,
    c_int,
    *mut c_int,
    c_uint,
) -> c_int;
type LibusbAllocTransfer = unsafe extern "C" fn(c_int) -> *mut LibusbTransfer;
type LibusbFreeTransfer = unsafe extern "C" fn(*mut LibusbTransfer);
type LibusbSubmitTransfer = unsafe extern "C" fn(*mut LibusbTransfer) -> c_int;
type LibusbCancelTransfer = unsafe extern "C" fn(*mut LibusbTransfer) -> c_int;
type LibusbHandleEventsTimeoutCompleted =
    unsafe extern "C" fn(*mut c_void, *mut Timeval, *mut c_int) -> c_int;

struct LibUsbApi {
    _lib: Library,
    ctx: *mut c_void,
    fn_open: LibusbOpenVidPid,
    fn_close: LibusbClose,
    fn_claim: LibusbClaimInterface,
    fn_release: LibusbReleaseInterface,
    fn_clear_halt: Option<LibusbClearHalt>,
    fn_bulk: LibusbBulkTransfer,
    fn_alloc: Option<LibusbAllocTransfer>,
    fn_free: Option<LibusbFreeTransfer>,
    fn_submit: Option<LibusbSubmitTransfer>,
    fn_cancel: Option<LibusbCancelTransfer>,
    fn_handle_events: Option<LibusbHandleEventsTimeoutCompleted>,
}

unsafe impl Send for LibUsbApi {}
unsafe impl Sync for LibUsbApi {}

static LIBUSB: OnceLock<Result<LibUsbApi, String>> = OnceLock::new();

fn get_libusb() -> Result<&'static LibUsbApi, String> {
    LIBUSB
        .get_or_init(|| {
            let dll_path = find_libusb_dll().ok_or_else(|| {
                "Không tìm thấy libusb-1.0.dll cạnh file exe hoặc trong C:\\Program Files\\TRCC"
                    .to_string()
            })?;
            let lib = unsafe { Library::new(&dll_path) }
                .map_err(|e| format!("Failed to load {}: {e}", dll_path.display()))?;

            unsafe {
                let fn_init: LibusbInit = *lib
                    .get(b"libusb_init\0")
                    .map_err(|e| format!("libusb_init missing: {e}"))?;
                let fn_open: LibusbOpenVidPid = *lib
                    .get(b"libusb_open_device_with_vid_pid\0")
                    .map_err(|e| format!("libusb_open_device_with_vid_pid missing: {e}"))?;
                let fn_close: LibusbClose = *lib
                    .get(b"libusb_close\0")
                    .map_err(|e| format!("libusb_close missing: {e}"))?;
                let fn_claim: LibusbClaimInterface = *lib
                    .get(b"libusb_claim_interface\0")
                    .map_err(|e| format!("libusb_claim_interface missing: {e}"))?;
                let fn_release: LibusbReleaseInterface = *lib
                    .get(b"libusb_release_interface\0")
                    .map_err(|e| format!("libusb_release_interface missing: {e}"))?;
                let fn_bulk: LibusbBulkTransfer = *lib
                    .get(b"libusb_bulk_transfer\0")
                    .map_err(|e| format!("libusb_bulk_transfer missing: {e}"))?;

                let fn_clear_halt = lib.get::<LibusbClearHalt>(b"libusb_clear_halt\0").ok().map(|s| *s);
                let fn_alloc = lib.get::<LibusbAllocTransfer>(b"libusb_alloc_transfer\0").ok().map(|s| *s);
                let fn_free = lib.get::<LibusbFreeTransfer>(b"libusb_free_transfer\0").ok().map(|s| *s);
                let fn_submit = lib.get::<LibusbSubmitTransfer>(b"libusb_submit_transfer\0").ok().map(|s| *s);
                let fn_cancel = lib.get::<LibusbCancelTransfer>(b"libusb_cancel_transfer\0").ok().map(|s| *s);
                let fn_handle_events = lib
                    .get::<LibusbHandleEventsTimeoutCompleted>(
                        b"libusb_handle_events_timeout_completed\0",
                    )
                    .ok()
                    .map(|s| *s);

                let mut ctx: *mut c_void = std::ptr::null_mut();
                let rc = fn_init(&mut ctx);
                if rc != 0 || ctx.is_null() {
                    return Err(format!("libusb_init failed (code {rc})"));
                }

                Ok(LibUsbApi {
                    _lib: lib,
                    ctx,
                    fn_open,
                    fn_close,
                    fn_claim,
                    fn_release,
                    fn_clear_halt,
                    fn_bulk,
                    fn_alloc,
                    fn_free,
                    fn_submit,
                    fn_cancel,
                    fn_handle_events,
                })
            }
        })
        .as_ref()
        .map_err(|e| e.clone())
}

fn find_libusb_dll() -> Option<PathBuf> {
    let mut cands = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("libusb-1.0.dll"));
        }
    }
    cands.push(PathBuf::from("libusb-1.0.dll"));
    cands.push(PathBuf::from(r"C:\Program Files\TRCC\libusb-1.0.dll"));
    cands.into_iter().find(|p| p.exists())
}

struct AsyncPipelineState {
    packet_ptr: *const u8,
    next_chunk: usize,
    in_flight: usize,
    failed: bool,
    err_status: c_int,
    fn_submit: LibusbSubmitTransfer,
}

unsafe extern "C" fn bulk_transfer_cb(t: *mut LibusbTransfer) {
    let st = &mut *((*t).user_data as *mut AsyncPipelineState);
    st.in_flight = st.in_flight.saturating_sub(1);

    if (*t).status != 0 || (*t).actual_length < CHUNK_SIZE as c_int {
        if !st.failed {
            st.failed = true;
            st.err_status = (*t).status;
        }
        return;
    }

    if !st.failed && st.next_chunk < TOTAL_CHUNKS {
        (*t).buffer = st.packet_ptr.add(st.next_chunk * CHUNK_SIZE) as *mut c_uchar;
        (*t).length = CHUNK_SIZE as c_int;
        (*t).actual_length = 0;
        (*t).status = 0;
        st.next_chunk += 1;
        let rc = (st.fn_submit)(t);
        if rc == 0 {
            st.in_flight += 1;
        } else {
            st.failed = true;
            st.err_status = rc;
        }
    }
}

pub struct WarframeLcd {
    api: &'static LibUsbApi,
    handle: *mut c_void,
    iface: c_int,
    ep_out: u8,
    transfers: Vec<*mut LibusbTransfer>,
    pub info: HandshakeInfo,
}

unsafe impl Send for WarframeLcd {}

impl WarframeLcd {
    /// Discover, open, claim WinUSB bulk interface via persistent libusb context, and handshake.
    pub fn connect() -> Result<Self, String> {
        let api = get_libusb()?;

        let handle = unsafe { (api.fn_open)(api.ctx, VID, PID) };
        if handle.is_null() {
            return Err(format!(
                "USB {VID:04X}:{PID:04X} không tìm thấy hoặc đang bị app khác chiếm dụng"
            ));
        }

        let mut claimed_iface = None;
        for iface in [1, 0] {
            let r = unsafe { (api.fn_claim)(handle, iface) };
            if r == 0 {
                claimed_iface = Some(iface);
                break;
            }
        }
        let Some(iface) = claimed_iface else {
            unsafe { (api.fn_close)(handle) };
            return Err(format!(
                "Không thể claim WinUSB interface trên {VID:04X}:{PID:04X}"
            ));
        };

        // Clear any leftover endpoint stalls from before sleep/reconnect
        if let Some(clear) = api.fn_clear_halt {
            unsafe {
                clear(handle, EP_OUT_DEFAULT);
                clear(handle, EP_IN_DEFAULT);
            }
        }

        let mut init_pkt = build_init_packet_type2();
        let mut last_err = String::new();
        for attempt in 1..=3 {
            let mut transferred = 0;
            let w_rc = unsafe {
                (api.fn_bulk)(
                    handle,
                    EP_OUT_DEFAULT,
                    init_pkt.as_mut_ptr(),
                    init_pkt.len() as c_int,
                    &mut transferred,
                    2000,
                )
            };
            if w_rc != 0 {
                last_err = format!("attempt {attempt} OUT failed (libusb {w_rc})");
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }

            std::thread::sleep(Duration::from_millis(50));

            let mut resp = [0u8; CHUNK_SIZE];
            let mut rx_len = 0;
            let r_rc = unsafe {
                (api.fn_bulk)(
                    handle,
                    EP_IN_DEFAULT,
                    resp.as_mut_ptr(),
                    resp.len() as c_int,
                    &mut rx_len,
                    2000,
                )
            };
            if r_rc != 0 || rx_len <= 0 {
                last_err = format!("attempt {attempt} IN failed (libusb {r_rc}, len={rx_len})");
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }

            let slice = &resp[..rx_len as usize];
            if validate_response_type2(slice, false) || validate_response_type2(slice, true) {
                if let Some(info) = parse_response_type2(slice) {
                    let mut transfers = Vec::new();
                    if let (Some(alloc), Some(_), Some(_), Some(_), Some(_)) = (
                        api.fn_alloc,
                        api.fn_free,
                        api.fn_submit,
                        api.fn_cancel,
                        api.fn_handle_events,
                    ) {
                        for _ in 0..PIPELINE_DEPTH {
                            let t = unsafe { alloc(0) };
                            if !t.is_null() {
                                transfers.push(t);
                            }
                        }
                    }

                    return Ok(Self {
                        api,
                        handle,
                        iface,
                        ep_out: EP_OUT_DEFAULT,
                        transfers,
                        info,
                    });
                }
            }
            last_err = format!("attempt {attempt} invalid handshake reply ({rx_len} bytes)");
            std::thread::sleep(Duration::from_millis(200));
        }

        unsafe {
            (api.fn_release)(handle, iface);
            (api.fn_close)(handle);
        }
        Err(format!("Handshake failed: {last_err}"))
    }

    /// Stream a pre-encoded 154,112-byte frame as 301 x 512-byte bulk transfers.
    /// Uses 16-deep async USB pipelining for consistent ~10-20ms frame delivery.
    pub fn send_packet(&self, packet: &[u8; FRAME_PACKET_LEN]) -> Result<(), String> {
        if !self.transfers.is_empty() {
            match self.send_packet_async(packet) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if let Some(clear) = self.api.fn_clear_halt {
                        unsafe { clear(self.handle, self.ep_out) };
                    }
                    return Err(e);
                }
            }
        }
        self.send_packet_sync(packet)
    }

    fn send_packet_async(&self, packet: &[u8; FRAME_PACKET_LEN]) -> Result<(), String> {
        let fn_submit = self.api.fn_submit.unwrap();
        let fn_cancel = self.api.fn_cancel.unwrap();
        let fn_handle = self.api.fn_handle_events.unwrap();

        let mut state = AsyncPipelineState {
            packet_ptr: packet.as_ptr(),
            next_chunk: 0,
            in_flight: 0,
            failed: false,
            err_status: 0,
            fn_submit,
        };
        let state_ptr = &mut state as *mut AsyncPipelineState as *mut c_void;

        // Prime the 16-URB pipeline
        for &t in &self.transfers {
            if state.next_chunk >= TOTAL_CHUNKS {
                break;
            }
            unsafe {
                (*t).dev_handle = self.handle;
                (*t).flags = 0;
                (*t).endpoint = self.ep_out;
                (*t).transfer_type = LIBUSB_TRANSFER_TYPE_BULK;
                (*t).timeout = 800;
                (*t).status = 0;
                (*t).length = CHUNK_SIZE as c_int;
                (*t).actual_length = 0;
                (*t).callback = Some(bulk_transfer_cb);
                (*t).user_data = state_ptr;
                (*t).buffer = state.packet_ptr.add(state.next_chunk * CHUNK_SIZE) as *mut c_uchar;
                (*t).num_iso_packets = 0;

                state.next_chunk += 1;
                let rc = fn_submit(t);
                if rc == 0 {
                    state.in_flight += 1;
                } else {
                    state.failed = true;
                    state.err_status = rc;
                    break;
                }
            }
        }

        let start = Instant::now();
        let mut cancelled = false;
        while state.in_flight > 0 {
            let mut tv = Timeval {
                tv_sec: 0,
                tv_usec: 100_000, // 100ms event step
            };
            let mut completed: c_int = 0;
            let rc = unsafe { fn_handle(self.api.ctx, &mut tv, &mut completed) };
            if (rc != 0 || start.elapsed() > Duration::from_millis(1500)) && !cancelled {
                cancelled = true;
                state.failed = true;
                if state.err_status == 0 {
                    state.err_status = if rc != 0 { rc } else { -7 }; // TIMEOUT
                }
                for &t in &self.transfers {
                    unsafe { fn_cancel(t) };
                }
            }
            // Hard safety drain cap to never spin forever if device physically vanished
            if cancelled && start.elapsed() > Duration::from_millis(2500) {
                break;
            }
        }

        if state.failed {
            return Err(format!("USB async write failed (status={})", state.err_status));
        }
        Ok(())
    }

    fn send_packet_sync(&self, packet: &[u8; FRAME_PACKET_LEN]) -> Result<(), String> {
        for (i, chunk) in packet.as_chunks::<CHUNK_SIZE>().0.iter().enumerate() {
            let mut transferred = 0;
            let rc = unsafe {
                (self.api.fn_bulk)(
                    self.handle,
                    self.ep_out,
                    chunk.as_ptr() as *mut c_uchar,
                    CHUNK_SIZE as c_int,
                    &mut transferred,
                    500,
                )
            };
            if rc != 0 || (transferred as usize) < CHUNK_SIZE {
                return Err(format!(
                    "USB bulk write failed at chunk {i} (libusb {rc}, transferred={transferred})"
                ));
            }
        }
        std::thread::sleep(Duration::from_millis(1));
        Ok(())
    }
}

impl Drop for WarframeLcd {
    fn drop(&mut self) {
        if let Some(free) = self.api.fn_free {
            for &t in &self.transfers {
                unsafe { free(t) };
            }
        }
        self.transfers.clear();
        unsafe {
            (self.api.fn_release)(self.handle, self.iface);
            (self.api.fn_close)(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libusb_transfer_abi_matches_x64_windows() {
        assert_eq!(std::mem::size_of::<LibusbTransfer>(), 64);
        assert_eq!(std::mem::offset_of!(LibusbTransfer, dev_handle), 0);
        assert_eq!(std::mem::offset_of!(LibusbTransfer, endpoint), 9);
        assert_eq!(std::mem::offset_of!(LibusbTransfer, timeout), 12);
        assert_eq!(std::mem::offset_of!(LibusbTransfer, status), 16);
        assert_eq!(std::mem::offset_of!(LibusbTransfer, length), 20);
        assert_eq!(std::mem::offset_of!(LibusbTransfer, actual_length), 24);
        assert_eq!(std::mem::offset_of!(LibusbTransfer, callback), 32);
        assert_eq!(std::mem::offset_of!(LibusbTransfer, user_data), 40);
        assert_eq!(std::mem::offset_of!(LibusbTransfer, buffer), 48);
        assert_eq!(std::mem::offset_of!(LibusbTransfer, num_iso_packets), 56);
    }

    #[test]
    fn init_packet_matches_type2_spec() {
        let pkt = build_init_packet_type2();
        assert_eq!(pkt.len(), 512);
        assert_eq!(&pkt[0..4], &[0xDA, 0xDB, 0xDC, 0xDD]);
        assert_eq!(pkt[12], 0x01);
        assert!(pkt[13..].iter().all(|&b| b == 0));
    }

    #[test]
    fn parse_real_warframe_handshake() {
        let mut resp = vec![0u8; 37];
        resp[0..4].copy_from_slice(&[0xDA, 0xDB, 0xDC, 0xDD]);
        resp[4] = 0x00;
        resp[5] = 0x3A;
        resp[12] = 0x01;
        resp[16] = 0x10;
        assert!(validate_response_type2(&resp, false));
        let info = parse_response_type2(&resp).unwrap();
        assert_eq!(info.pm, 58);
        assert_eq!(info.sub, 0);
    }

    #[test]
    fn encode_frame_header_and_alignment() {
        let rgb = vec![0u8; RGB888_LEN];
        let mut pkt = [0u8; FRAME_PACKET_LEN];
        encode_frame_into(&rgb, 100, 0, &mut pkt);
        assert_eq!(pkt.len(), 154_112);
        assert_eq!(pkt.len() % 512, 0);
        assert_eq!(&pkt[0..8], &[0xDA, 0xDB, 0xDC, 0xDD, 0x02, 0x00, 0x01, 0x00]);
        assert_eq!(&pkt[8..12], &[240, 0, 64, 1]);
        assert_eq!(&pkt[16..20], &153_600u32.to_le_bytes());
    }
}
