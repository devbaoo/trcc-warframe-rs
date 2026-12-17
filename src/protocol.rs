//! USB Type-2 ("H") protocol for Thermalright Frozen Warframe SE (0416:5302, PM=58).
//!
//! v0.3.1 memory-safety & stability architecture:
//! - Persistent process-wide `libusb` context (never tears down/re-inits on reconnects)
//! - Heap-pinned 8-URB Async Pipelined Bulk Transfer (`Box<AsyncPipeline>`) — NEVER passes stack
//!   pointers to C callbacks and tracks per-slot `active` state so in-flight transfers are NEVER
//!   re-submitted (`-6 LIBUSB_ERROR_BUSY`) or freed prematurely (`0xC0000005` UAF impossible).
//! - Clean `SendError::Transient` vs `SendError::Fatal` handling with automatic `libusb_clear_halt`.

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
const PIPELINE_DEPTH: usize = 8;

#[derive(Debug, Clone)]
pub struct HandshakeInfo {
    pub pm: u8,
    pub sub: u8,
    #[allow(dead_code)]
    pub serial: String,
    pub width: usize,
    pub height: usize,
}

#[derive(Debug, Clone)]
pub enum SendError {
    /// Endpoint hiccup; all in-flight transfers drained cleanly, handle still valid.
    Transient(String),
    /// Handle/device unresponsive; caller must drop `WarframeLcd` immediately and reconnect.
    Fatal(String),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transient(s) | Self::Fatal(s) => f.write_str(s),
        }
    }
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

// ── Dynamic libusb-1.0.dll FFI (persistent context + heap-safe async pipeline) ──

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

                let fn_clear_halt = lib
                    .get::<LibusbClearHalt>(b"libusb_clear_halt\0")
                    .ok()
                    .map(|s| *s);
                let fn_alloc = lib
                    .get::<LibusbAllocTransfer>(b"libusb_alloc_transfer\0")
                    .ok()
                    .map(|s| *s);
                let fn_free = lib
                    .get::<LibusbFreeTransfer>(b"libusb_free_transfer\0")
                    .ok()
                    .map(|s| *s);
                let fn_submit = lib
                    .get::<LibusbSubmitTransfer>(b"libusb_submit_transfer\0")
                    .ok()
                    .map(|s| *s);
                let fn_cancel = lib
                    .get::<LibusbCancelTransfer>(b"libusb_cancel_transfer\0")
                    .ok()
                    .map(|s| *s);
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

struct SlotCtx {
    pipeline: *mut AsyncPipeline,
    slot_idx: usize,
}

struct TransferSlot {
    transfer: *mut LibusbTransfer,
    ctx: Box<SlotCtx>,
    active: bool,
}

/// Heap-allocated, stable-address async transfer pool.
/// Owns its own 154 KB frame buffer so in-flight DMA/URB buffers remain valid even on timeout.
struct AsyncPipeline {
    buf: Box<[u8; FRAME_PACKET_LEN]>,
    slots: Vec<TransferSlot>,
    next_chunk: usize,
    in_flight: usize,
    failed: bool,
    abandoned: bool,
    err_status: c_int,
    fn_submit: LibusbSubmitTransfer,
    fn_free: LibusbFreeTransfer,
}

impl AsyncPipeline {
    fn new(api: &'static LibUsbApi) -> Option<Box<Self>> {
        let (fn_alloc, fn_free, fn_submit, _, _) = (
            api.fn_alloc?,
            api.fn_free?,
            api.fn_submit?,
            api.fn_cancel?,
            api.fn_handle_events?,
        );

        let mut pipe = Box::new(Self {
            buf: Box::new([0u8; FRAME_PACKET_LEN]),
            slots: Vec::with_capacity(PIPELINE_DEPTH),
            next_chunk: 0,
            in_flight: 0,
            failed: false,
            abandoned: false,
            err_status: 0,
            fn_submit,
            fn_free,
        });

        let pipe_ptr: *mut AsyncPipeline = &mut *pipe;
        for idx in 0..PIPELINE_DEPTH {
            let t = unsafe { fn_alloc(0) };
            if t.is_null() {
                break;
            }
            pipe.slots.push(TransferSlot {
                transfer: t,
                ctx: Box::new(SlotCtx {
                    pipeline: pipe_ptr,
                    slot_idx: idx,
                }),
                active: false,
            });
        }

        if pipe.slots.is_empty() {
            None
        } else {
            Some(pipe)
        }
    }

    unsafe fn free_all_transfers(&mut self) {
        debug_assert_eq!(self.in_flight, 0);
        for slot in self.slots.drain(..) {
            (self.fn_free)(slot.transfer);
        }
    }
}

unsafe extern "C" fn bulk_transfer_cb(t: *mut LibusbTransfer) {
    let sctx = &*((*t).user_data as *const SlotCtx);
    let pipe = &mut *sctx.pipeline;

    if let Some(slot) = pipe.slots.get_mut(sctx.slot_idx) {
        slot.active = false;
    }
    pipe.in_flight = pipe.in_flight.saturating_sub(1);

    // If this pipeline was abandoned after a hung USB handle, never resubmit!
    if pipe.abandoned {
        return;
    }

    if (*t).status != 0 || (*t).actual_length < CHUNK_SIZE as c_int {
        if !pipe.failed {
            pipe.failed = true;
            pipe.err_status = (*t).status;
        }
        return;
    }

    if !pipe.failed && pipe.next_chunk < TOTAL_CHUNKS {
        (*t).buffer = pipe.buf.as_mut_ptr().add(pipe.next_chunk * CHUNK_SIZE);
        (*t).length = CHUNK_SIZE as c_int;
        (*t).actual_length = 0;
        (*t).status = 0;
        pipe.next_chunk += 1;

        let rc = (pipe.fn_submit)(t);
        if rc == 0 {
            if let Some(slot) = pipe.slots.get_mut(sctx.slot_idx) {
                slot.active = true;
            }
            pipe.in_flight += 1;
        } else {
            pipe.failed = true;
            pipe.err_status = rc;
        }
    }
}

pub struct WarframeLcd {
    api: &'static LibUsbApi,
    handle: *mut c_void,
    iface: c_int,
    ep_out: u8,
    pipeline: Option<Box<AsyncPipeline>>,
    /// Raw pointer to an abandoned pipeline if a USB timeout couldn't drain before close.
    /// Drained after `libusb_close` in `Drop` — NEVER freed while `in_flight > 0`!
    abandoned_pipeline: Option<*mut AsyncPipeline>,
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
                    let pipeline = AsyncPipeline::new(api);
                    return Ok(Self {
                        api,
                        handle,
                        iface,
                        ep_out: EP_OUT_DEFAULT,
                        pipeline,
                        abandoned_pipeline: None,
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
    pub fn send_packet(&mut self, packet: &[u8; FRAME_PACKET_LEN]) -> Result<(), SendError> {
        if self.abandoned_pipeline.is_some() {
            return Err(SendError::Fatal("USB handle already abandoned".to_string()));
        }
        if self.pipeline.is_some() {
            return self.send_packet_async(packet);
        }
        self.send_packet_sync(packet)
    }

    fn send_packet_async(&mut self, packet: &[u8; FRAME_PACKET_LEN]) -> Result<(), SendError> {
        let fn_submit = self.api.fn_submit.unwrap();
        let fn_cancel = self.api.fn_cancel.unwrap();
        let fn_handle = self.api.fn_handle_events.unwrap();

        let pipe = self.pipeline.as_mut().unwrap();
        debug_assert_eq!(pipe.in_flight, 0);

        // Copy frame into our heap-pinned buffer (154 KB memcpy takes ~15 microseconds)
        pipe.buf.copy_from_slice(packet);
        pipe.next_chunk = 0;
        pipe.in_flight = 0;
        pipe.failed = false;
        pipe.abandoned = false;
        pipe.err_status = 0;

        let buf_ptr = pipe.buf.as_mut_ptr();
        for slot in &mut pipe.slots {
            if pipe.next_chunk >= TOTAL_CHUNKS {
                break;
            }
            let t = slot.transfer;
            let user_data = (&*slot.ctx as *const SlotCtx) as *mut c_void;
            unsafe {
                (*t).dev_handle = self.handle;
                (*t).flags = 0;
                (*t).endpoint = self.ep_out;
                (*t).transfer_type = LIBUSB_TRANSFER_TYPE_BULK;
                (*t).timeout = 1500;
                (*t).status = 0;
                (*t).length = CHUNK_SIZE as c_int;
                (*t).actual_length = 0;
                (*t).callback = Some(bulk_transfer_cb);
                (*t).user_data = user_data;
                (*t).buffer = buf_ptr.add(pipe.next_chunk * CHUNK_SIZE);
                (*t).num_iso_packets = 0;

                pipe.next_chunk += 1;
                let rc = fn_submit(t);
                if rc == 0 {
                    slot.active = true;
                    pipe.in_flight += 1;
                } else {
                    pipe.failed = true;
                    pipe.err_status = rc;
                    break;
                }
            }
        }

        let start = Instant::now();
        let mut cancelled = false;
        while pipe.in_flight > 0 {
            let mut tv = Timeval {
                tv_sec: 0,
                tv_usec: 50_000, // 50ms event step
            };
            let mut completed: c_int = 0;
            let rc = unsafe { fn_handle(self.api.ctx, &mut tv, &mut completed) };

            if (rc != 0 || start.elapsed() > Duration::from_millis(2500)) && !cancelled {
                cancelled = true;
                pipe.failed = true;
                if pipe.err_status == 0 {
                    pipe.err_status = if rc != 0 { rc } else { -7 };
                }
                // Cancel ONLY currently active slots
                for slot in &pipe.slots {
                    if slot.active {
                        unsafe { fn_cancel(slot.transfer) };
                    }
                }
            }

            // If still hung 3.5s after cancel, abandon safely (NEVER UAF or free in-flight!)
            if cancelled && start.elapsed() > Duration::from_millis(6000) {
                pipe.abandoned = true;
                let err = pipe.err_status;
                let leaked_ptr = Box::into_raw(self.pipeline.take().unwrap());
                self.abandoned_pipeline = Some(leaked_ptr);
                return Err(SendError::Fatal(format!(
                    "USB async hung after cancel (status={err}); reconnecting"
                )));
            }
        }

        if pipe.failed {
            let status = pipe.err_status;
            if let Some(clear) = self.api.fn_clear_halt {
                unsafe { clear(self.handle, self.ep_out) };
            }
            // NO_DEVICE (-4) or LIBUSB_TRANSFER_NO_DEVICE (5) -> reconnect immediately
            if status == -4 || status == 5 {
                return Err(SendError::Fatal(format!(
                    "USB device disconnected (status={status})"
                )));
            }
            return Err(SendError::Transient(format!(
                "USB async write failed (status={status})"
            )));
        }

        Ok(())
    }

    fn send_packet_sync(&self, packet: &[u8; FRAME_PACKET_LEN]) -> Result<(), SendError> {
        for (i, chunk) in packet.as_chunks::<CHUNK_SIZE>().0.iter().enumerate() {
            let mut transferred = 0;
            let rc = unsafe {
                (self.api.fn_bulk)(
                    self.handle,
                    self.ep_out,
                    chunk.as_ptr() as *mut c_uchar,
                    CHUNK_SIZE as c_int,
                    &mut transferred,
                    800,
                )
            };
            if rc != 0 || (transferred as usize) < CHUNK_SIZE {
                let msg = format!(
                    "USB bulk write failed at chunk {i} (libusb {rc}, transferred={transferred})"
                );
                return if rc == -4 {
                    Err(SendError::Fatal(msg))
                } else {
                    Err(SendError::Transient(msg))
                };
            }
        }
        std::thread::sleep(Duration::from_millis(1));
        Ok(())
    }
}

impl Drop for WarframeLcd {
    fn drop(&mut self) {
        // Normal clean pipeline (guaranteed in_flight == 0): free transfers before closing handle
        if let Some(mut pipe) = self.pipeline.take() {
            if pipe.in_flight == 0 {
                unsafe { pipe.free_all_transfers() };
            } else {
                pipe.abandoned = true;
                self.abandoned_pipeline = Some(Box::into_raw(pipe));
            }
        }

        unsafe {
            (self.api.fn_release)(self.handle, self.iface);
            (self.api.fn_close)(self.handle);
        }

        // If a pipeline was abandoned, closing the handle aborts remaining WinUSB IRPs.
        // Pump events briefly to reclaim it cleanly; if STILL in-flight, intentionally leak
        // rather than risking a use-after-free crash.
        if let Some(raw_pipe) = self.abandoned_pipeline.take() {
            if let Some(fn_handle) = self.api.fn_handle_events {
                let deadline = Instant::now() + Duration::from_millis(500);
                while unsafe { (*raw_pipe).in_flight > 0 } && Instant::now() < deadline {
                    let mut tv = Timeval {
                        tv_sec: 0,
                        tv_usec: 25_000,
                    };
                    let mut completed: c_int = 0;
                    unsafe { fn_handle(self.api.ctx, &mut tv, &mut completed) };
                }
            }
            if unsafe { (*raw_pipe).in_flight == 0 } {
                let mut pipe = unsafe { Box::from_raw(raw_pipe) };
                unsafe { pipe.free_all_transfers() };
            }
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
