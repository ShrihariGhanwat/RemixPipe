use super::*;
use alternate_controls::{AlternateAdvertisement, AlternateBus};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum DeviceKey {
    Usbfs(RawFd),
    #[cfg(target_os = "macos")]
    Darwin(usize),
}

impl DeviceKey {
    fn usbfs(self) -> Option<RawFd> {
        match self {
            Self::Usbfs(fd) => Some(fd),
            #[cfg(target_os = "macos")]
            Self::Darwin(_) => None,
        }
    }
}

// LIFE-7: bcdDevice exactly as the device descriptor carries it. rusb's
// `Version::from_bcd` folds the high byte into a decimal major
// (`major = (raw >> 8 & 0xf) + 10 * (raw >> 12)`), so re-encoding it loses
// revisions whose high byte has a nibble of 0xA-0xF (0x0A00 became 0x1000).
// Linux compares the raw `le16_to_cpu(dev->descriptor.bcdDevice)`
// (references/linux/sound/usb/quirks.c, the Amanero bcdDevice switch).
pub(super) fn descriptor_revision(raw: &libusb1_sys::libusb_device_descriptor) -> u16 {
    raw.bcdDevice
}

/// The raw bcdDevice of `device` (LIFE-7), read through libusb's cached
/// device descriptor rather than rusb's decimal `Version`.
pub(crate) fn device_revision<T: rusb::UsbContext>(device: &rusb::Device<T>) -> u16 {
    let mut raw = std::mem::MaybeUninit::<libusb1_sys::libusb_device_descriptor>::uninit();
    // SAFETY: `device` keeps its libusb_device referenced for this borrow, and
    // libusb_get_device_descriptor only copies the cached descriptor into
    // `raw` (it always succeeds since libusb 1.0.16).
    let status =
        unsafe { libusb1_sys::libusb_get_device_descriptor(device.as_raw(), raw.as_mut_ptr()) };
    if status != 0 {
        dev_eprintln!("[USB] device descriptor unavailable for bcdDevice ({status})");
        return 0;
    }
    // SAFETY: a zero status means libusb filled the whole descriptor.
    descriptor_revision(unsafe { &raw.assume_init() })
}

// Connect the log at the context that owns the asynchronous transfers. Never
// use a process-wide callback: another USB client may own another context.
fn forward_libusb_warnings(context: &Context) {
    use libusb1_sys::{
        constants::{LIBUSB_LOG_CB_CONTEXT, LIBUSB_LOG_LEVEL_WARNING},
        libusb_set_debug, libusb_set_log_cb,
    };

    // SAFETY: Context keeps the pointer live. The callback is static and owns
    // no resources that could outlive the context.
    unsafe {
        libusb_set_log_cb(
            context.as_raw(),
            Some(libusb_warning),
            LIBUSB_LOG_CB_CONTEXT,
        );
        libusb_set_debug(context.as_raw(), LIBUSB_LOG_LEVEL_WARNING);
    }
}

#[cfg(target_os = "macos")]
struct NativeSubmitDiagnostic {
    context: *mut libusb1_sys::libusb_context,
    error: Option<String>,
}

#[cfg(target_os = "macos")]
thread_local! {
    static NATIVE_SUBMIT: std::cell::RefCell<Option<NativeSubmitDiagnostic>> =
        const { std::cell::RefCell::new(None) };
}

/// Darwin logs the original error synchronously, immediately before mapping
/// it to a libusb code. Associate it only with this call and USB context.
#[cfg(target_os = "macos")]
pub(super) fn darwin_iso_submit(
    context: &Context,
    submit: impl FnOnce() -> i32,
) -> (i32, Option<String>) {
    let previous = NATIVE_SUBMIT.with(|capture| {
        capture.replace(Some(NativeSubmitDiagnostic {
            context: context.as_raw(),
            error: None,
        }))
    });
    let result = submit();
    let error = NATIVE_SUBMIT.with(|capture| capture.replace(previous).and_then(|row| row.error));
    (result, error)
}

extern "system" fn libusb_warning(
    context: *mut libusb1_sys::libusb_context,
    level: libc::c_int,
    message: *mut c_void,
) {
    use libusb1_sys::constants::{LIBUSB_LOG_LEVEL_ERROR, LIBUSB_LOG_LEVEL_WARNING};
    use std::{cell::Cell, ffi::CStr};

    if message.is_null() || !matches!(level, LIBUSB_LOG_LEVEL_ERROR | LIBUSB_LOG_LEVEL_WARNING) {
        return;
    }
    thread_local! { static LOGGING: Cell<bool> = const { Cell::new(false) }; }
    let _ = LOGGING.try_with(|logging| {
        if logging.replace(true) {
            return;
        }
        // A consumer's logger must not unwind through libusb's C stack, or
        // recursively forward a message if logging itself calls into libusb.
        let _ = std::panic::catch_unwind(|| {
            // SAFETY: libusb supplies a NUL-terminated message for this call.
            let message = unsafe { CStr::from_ptr(message.cast()) }.to_string_lossy();
            let message = message.trim_end();
            #[cfg(target_os = "macos")]
            if level == LIBUSB_LOG_LEVEL_ERROR {
                let _ = NATIVE_SUBMIT.try_with(|capture| {
                    if let Some(row) = capture
                        .borrow_mut()
                        .as_mut()
                        .filter(|r| r.context == context)
                    {
                        row.error = Some(message.to_owned());
                    }
                });
            }
            #[cfg(not(target_os = "macos"))]
            let _ = context;
            log_warn!(target: "usbdac_core::transport::libusb", "{}", message);
        });
        logging.set(false);
    });
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn darwin_submit_diagnostic_is_scoped_to_the_call_and_context() {
    use libusb1_sys::constants::{LIBUSB_ERROR_OTHER, LIBUSB_LOG_LEVEL_ERROR};

    let context = Context::new().unwrap();
    let emit = |raw, message: &'static [u8]| {
        libusb_warning(
            raw,
            LIBUSB_LOG_LEVEL_ERROR,
            message.as_ptr().cast_mut().cast(),
        );
    };
    let (status, native) = darwin_iso_submit(&context, || {
        emit(
            context.as_raw(),
            b"[submit_iso_transfer] native result 0xe000404f\n\0",
        );
        emit(std::ptr::null_mut(), b"unrelated context\0");
        LIBUSB_ERROR_OTHER
    });
    assert_eq!(status, LIBUSB_ERROR_OTHER);
    assert_eq!(
        native.as_deref(),
        Some("[submit_iso_transfer] native result 0xe000404f")
    );
    assert_eq!(darwin_iso_submit(&context, || 0), (0, None));
}

pub(super) fn badd_snapshot_matches(
    active_id: u8,
    header: &[u8; 9],
    raw: &[u8],
    snapshot: &[u8],
) -> bool {
    active_id != 0
        && header[0] == 9
        && header[1] == 2
        && header[5] == active_id
        && raw.len() >= 9
        && raw[..9] == *header
        && raw == snapshot
}

/// Return the witnessed BADD capability, or unknown (zero) if unavailable or busy.
pub fn badd_descriptor_witness(fd: RawFd, active_id: u8, snapshot: &[u8]) -> u8 {
    try_badd_descriptor_witness(fd, active_id, snapshot).unwrap_or(0)
}

/// A bounded read-only witness, reserved against native session ownership.
/// On Linux and Android, libusb wraps the fd only to cache descriptors and
/// query speed; witness controls use synchronous usbfs ioctl, never an event
/// pump or asynchronous URB. Descriptor caching may change the file offset.
/// The caller must keep `fd` live until its initial duplication completes.
pub fn try_badd_descriptor_witness(
    fd: RawFd,
    active_id: u8,
    snapshot: &[u8],
) -> Result<u8, crate::Error> {
    if !cfg!(any(target_os = "linux", target_os = "android")) {
        return Ok(0);
    }
    if fd < 0 || active_id == 0 || snapshot.len() < 9 || snapshot.len() > 16384 {
        return Ok(0);
    }
    let duplicated = unsafe { libc::dup(fd) };
    if duplicated < 0 {
        return Ok(0);
    }
    let owned = OwnedUsbFd(duplicated);
    // Reserve the stable duplicate, not a caller-owned descriptor that may be reused.
    let _reservation = super::context::SessionContext::reserve(owned.0)?;
    prepare_direct_usb_libusb();
    let result = (|| -> Option<u8> {
        let context = Context::new().ok()?;
        let handle = unsafe { context.open_device_with_fd(owned.0) }.ok()?;
        let read_control = |request: u8, value: u16, buf: &mut [u8]| {
            let transfer = UsbfsControlTransfer {
                request_type: 0x80,
                request,
                value,
                index: 0,
                length: u16::try_from(buf.len()).ok()?,
                timeout_ms: 500,
                data: buf.as_mut_ptr().cast(),
            };
            source_control(DeviceKey::Usbfs(owned.0), None, &transfer).ok()
        };
        let mut active = [0u8; 1];
        let get_active = |data: &mut [u8]| read_control(0x08, 0, data) == Some(1);
        if !get_active(&mut active) || active[0] != active_id {
            return None;
        }
        let device = handle.device();
        let speed = device.speed();
        let config = device.active_config_descriptor().ok()?;
        if config.number() != active_id || handle.active_configuration().ok()? != active_id {
            return None;
        }
        let count = device.device_descriptor().ok()?.num_configurations();
        let mut index = None;
        for n in 0..count {
            let c = device.config_descriptor(n).ok()?;
            if c.number() == active_id && index.replace(n).is_some() {
                return None;
            }
        }
        let index = index?;
        let read = |buf: &mut [u8]| read_control(0x06, 0x0200 | u16::from(index), buf);
        let mut header = [0u8; 9];
        if read(&mut header) != Some(9)
            || header[0] != 9
            || header[1] != 2
            || header[5] != active_id
        {
            return None;
        }
        let len = usize::from(u16::from_le_bytes([header[2], header[3]]));
        if !(9..=16384).contains(&len) || len != snapshot.len() {
            return None;
        }
        let mut raw = vec![0; len];
        if read(&mut raw) != Some(len) || !badd_snapshot_matches(active_id, &header, &raw, snapshot)
        {
            return None;
        }
        let proved = super::adc3::badd_only_fixed_rate_witness(&config, &raw, speed);
        active[0] = 0;
        if !get_active(&mut active) || active[0] != active_id {
            return None;
        }
        Some(proved)
    })();
    Ok(result.unwrap_or(0))
}

#[derive(Debug)]
pub(super) struct OwnedUsbFd(pub(super) RawFd);

impl Drop for OwnedUsbFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
pub(super) struct DarwinOwner {
    pub(super) handle: Arc<DeviceHandle<Context>>,
    pub(super) claimed: Vec<u8>,
    pub(super) captured: bool,
}
#[cfg(target_os = "macos")]
impl Drop for DarwinOwner {
    fn drop(&mut self) {
        for &interface in self.claimed.iter().rev() {
            match self.handle.release_interface(interface) {
                Ok(()) => log_info!("[USB] host_usb_handback operation=release_interface interface={interface} result=success"),
                Err(error) => log_error!("[USB] host_usb_handback operation=release_interface interface={interface} result=error kind={:?} detail={error}", host_usb_failure_kind(error)),
            }
        }
        if self.captured {
            match self.handle.attach_kernel_driver(0) {
                Ok(()) => log_info!("[USB] host_usb_handback operation=reattach_kernel_driver result=success"),
                Err(error) => log_error!("[USB] host_usb_handback operation=reattach_kernel_driver result=error kind={:?} detail={error}; reconnect the USB device to restore its system driver", host_usb_failure_kind(error)),
            }
        }
    }
}

/// Run a control transfer through the actual source. Darwin uses the same
/// libusb handle that owns the claims and asynchronous transfers.
pub(super) fn source_control(
    key: DeviceKey,
    handle: Option<&DeviceHandle<Context>>,
    request: &UsbfsControlTransfer,
) -> std::io::Result<usize> {
    if let Some(fd) = key.usbfs() {
        let result = unsafe { libc::ioctl(fd, USBDEVFS_CONTROL, request) };
        return if result < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(result as usize)
        };
    }
    #[cfg(target_os = "macos")]
    {
        let handle = handle.expect("Darwin handle");
        let timeout = Duration::from_millis(u64::from(request.timeout_ms));
        let data = unsafe {
            std::slice::from_raw_parts_mut(request.data.cast::<u8>(), usize::from(request.length))
        };
        let result = if request.request_type & 0x80 != 0 {
            handle.read_control(
                request.request_type,
                request.request,
                request.value,
                request.index,
                data,
                timeout,
            )
        } else {
            handle.write_control(
                request.request_type,
                request.request,
                request.value,
                request.index,
                data,
                timeout,
            )
        };
        result.map_err(|error| match error {
            rusb::Error::NoDevice => std::io::Error::from_raw_os_error(libc::ENODEV),
            _ => std::io::Error::other(error.to_string()),
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = handle;
        unreachable!()
    }
}

#[derive(Debug, Clone)]
pub struct UsbDevice {
    pub(super) fd: DeviceKey,
    #[cfg(target_os = "macos")]
    pub(super) darwin: Option<Arc<DarwinOwner>>,
    pub(super) _fd_owner: Option<Arc<OwnedUsbFd>>,
    pub(super) claimed_interfaces: Arc<[u8]>,
    pub vendor_id: u16,
    pub product_id: u16,
    pub product_name: String,
    pub device_name: Option<String>,
}

impl UsbDevice {
    pub fn try_new(
        fd: RawFd,
        vendor_id: u16,
        product_id: u16,
        product_name: String,
        device_name: Option<String>,
        claimed_interfaces: Vec<u8>,
    ) -> Result<Self, String> {
        let duplicated_fd = unsafe { libc::dup(fd) };
        if duplicated_fd < 0 {
            return Err(format!(
                "Failed to duplicate USB file descriptor: {}",
                std::io::Error::last_os_error()
            ));
        }

        Ok(Self {
            fd: DeviceKey::Usbfs(duplicated_fd),
            #[cfg(target_os = "macos")]
            darwin: None,
            _fd_owner: Some(Arc::new(OwnedUsbFd(duplicated_fd))),
            claimed_interfaces: claimed_interfaces.into(),
            vendor_id,
            product_id,
            product_name,
            device_name,
        })
    }

    pub(super) fn same_owner(&self, other: &Self) -> bool {
        if let (Some(left), Some(right)) = (&self._fd_owner, &other._fd_owner) {
            return Arc::ptr_eq(left, right);
        }
        #[cfg(target_os = "macos")]
        if let (Some(left), Some(right)) = (&self.darwin, &other.darwin) {
            return Arc::ptr_eq(left, right);
        }
        false
    }

    pub(super) fn control_handle(&self) -> Option<Arc<DeviceHandle<Context>>> {
        #[cfg(target_os = "macos")]
        if let Some(owner) = &self.darwin {
            return Some(owner.handle.clone());
        }
        None
    }

    pub(super) fn feature_unit_control(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
    ) -> std::io::Result<usize> {
        self.feature_unit_control_inner(
            request_type,
            request,
            value,
            index,
            data,
            Duration::from_secs(1),
            false,
        )
    }

    pub(super) fn feature_unit_control_timed(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
        timeout: Duration,
    ) -> std::io::Result<usize> {
        self.feature_unit_control_inner(request_type, request, value, index, data, timeout, true)
    }

    fn feature_unit_control_inner(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
        timeout: Duration,
        bounded_delay: bool,
    ) -> std::io::Result<usize> {
        let started = std::time::Instant::now();
        if timeout.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "routing deadline expired",
            ));
        }
        if !self.claimed_interfaces.contains(&(index as u8)) {
            return Err(std::io::Error::other(
                "AudioControl interface is not claimed",
            ));
        }
        let length = u16::try_from(data.len()).map_err(std::io::Error::other)?;
        // LIFE2-3 with VOL-10: on a delay row the gap is kept against the
        // stream's status monitor too, which sends from another thread
        // (`class_gap`). The turn ends with the reply; the sleep below then
        // spaces this thread's next request as before.
        let class_delay = if request_type & 0x60 == USB_TYPE_CLASS {
            Duration::from_micros(settings().control_delay_us())
        } else {
            Duration::ZERO
        };
        // This attachment's record: another device's requests do not hold it.
        let gap = (!class_delay.is_zero()).then(super::class_gap::device_class_gap);
        let turn = if let Some(gap) = &gap {
            let limit = bounded_delay.then(|| started + timeout);
            Some(gap.acquire(class_delay, limit).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "routing deadline while waiting for the control delay",
                )
            })?)
        } else {
            None
        };
        #[cfg(test)]
        {
            if let Some(result) = super::fake_dac::dispatch(
                self.fd.usbfs().unwrap(),
                request_type,
                request,
                value,
                index,
                data,
            ) {
                return result;
            }
        }
        let transfer = UsbfsControlTransfer {
            request_type,
            request,
            value,
            index,
            length,
            timeout_ms: timeout
                .as_millis()
                .saturating_add(if timeout.subsec_nanos() % 1_000_000 != 0 {
                    1
                } else {
                    0
                })
                .clamp(1, u32::MAX as u128) as u32,
            data: data.as_mut_ptr().cast(),
        };
        // This synchronous ioctl does not reap URBs. A separate libusb control
        // context on the same fd could consume the output context's completions.
        #[cfg(target_os = "macos")]
        let result = if let Some(owner) = &self.darwin {
            source_control(self.fd, Some(&owner.handle), &transfer)
        } else {
            let n = unsafe {
                libc::ioctl(
                    self.fd.usbfs().expect("usbfs source"),
                    USBDEVFS_CONTROL,
                    &transfer,
                )
            };
            if n < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        };
        #[cfg(not(target_os = "macos"))]
        let result = {
            let n = unsafe {
                libc::ioctl(
                    self.fd.usbfs().expect("usbfs source"),
                    USBDEVFS_CONTROL,
                    &transfer,
                )
            };
            if n < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        };
        drop(turn);
        if request_type & 0x60 == USB_TYPE_CLASS {
            let delay = settings().control_delay_us();
            if delay > 0 {
                let delay = Duration::from_micros(delay);
                if bounded_delay {
                    let left = timeout.saturating_sub(started.elapsed());
                    if left < delay {
                        thread::sleep(left);
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "routing deadline during control delay",
                        ));
                    }
                }
                thread::sleep(delay);
            }
        }
        result
    }
}

pub(super) struct IdleLock {
    #[cfg(target_os = "macos")]
    owner: Option<Arc<DarwinOwner>>,
    pub(super) device_fd: DeviceKey,
    pub(super) context: Context,
    pub(super) handle: Arc<DeviceHandle<Context>>,
    pub(super) claimed_interfaces: Arc<[u8]>,
    pub(super) active_interfaces: Mutex<Vec<u8>>,
    // Keep the wrapped descriptor alive until after the libusb handle drops.
    pub(super) fd_owner: Option<Arc<OwnedUsbFd>>,
}

pub(super) struct ClaimedHandle {
    // Drop before the libusb handle/context; armed only by exclusive setup.
    pub(super) itf_mode: ItfModeLease,
    pub(super) adc3_power: Adc3PowerLease,
    #[cfg(target_os = "macos")]
    owner: Option<Arc<DarwinOwner>>,
    pub(super) device_fd: DeviceKey,
    pub(super) context: Context,
    pub(super) handle: Arc<DeviceHandle<Context>>,
    pub(super) claimed_interfaces: Arc<[u8]>,
    pub(super) active_interfaces: Mutex<Vec<u8>>,
    // Keep the wrapped descriptor alive until after the libusb handle drops.
    pub(super) fd_owner: Option<Arc<OwnedUsbFd>>,
}

// linux/usbdevice_fs.h; use libc's architecture-specific ioctl encoding.
#[repr(C)]
pub(super) struct UsbfsControlTransfer {
    pub(super) request_type: u8,
    pub(super) request: u8,
    pub(super) value: u16,
    pub(super) index: u16,
    pub(super) length: u16,
    pub(super) timeout_ms: u32,
    pub(super) data: *mut c_void,
}

#[repr(C)]
pub(super) struct UsbfsSetInterface {
    pub(super) interface: libc::c_uint,
    pub(super) altsetting: libc::c_uint,
}

// `libc`'s ioctl-number helpers take u32 arguments on Linux and Android but u64
// on the other hosts, which only type-check and unit-test this code.
#[cfg(any(target_os = "linux", target_os = "android"))]
const fn ioctl_nr<T>(read: bool, write: bool, number: u8) -> IoctlRequest {
    match (read, write) {
        (true, true) => libc::_IOWR::<T>(b'U' as u32, number as u32),
        (true, false) => libc::_IOR::<T>(b'U' as u32, number as u32),
        (false, true) => libc::_IOW::<T>(b'U' as u32, number as u32),
        (false, false) => libc::_IO(b'U' as u32, number as u32),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
const fn ioctl_nr<T>(read: bool, write: bool, number: u8) -> IoctlRequest {
    match (read, write) {
        (true, true) => libc::_IOWR::<T>(b'U' as u64, number as u64),
        (true, false) => libc::_IOR::<T>(b'U' as u64, number as u64),
        (false, true) => libc::_IOW::<T>(b'U' as u64, number as u64),
        (false, false) => libc::_IO(b'U' as u64, number as u64),
    }
}

/// Retries of SET_INTERFACE after a protocol error, as Linux allows.
pub(super) const SET_INTERFACE_MAX_RETRIES: u32 = 5;

/// Runs `attempt` (one SET_INTERFACE) and retries it while it fails with a
/// protocol error, at most [`SET_INTERFACE_MAX_RETRIES`] times, sleeping
/// 5, 10, 20, 40 and 80 ms before the retries. Linux does exactly this for
/// `-EPROTO` and nothing else (`references/linux/sound/usb/endpoint.c:937-947`,
/// `endpoint_set_interface`): a transient protocol error on the control pipe,
/// common right after a rate change or on a marginal cable or hub, is
/// recovered inside the call. Any other error (a gone device, an unknown
/// interface or alternate) returns at once.
pub(super) fn set_interface_retrying<E: std::fmt::Display>(
    mut attempt: impl FnMut() -> Result<(), E>,
    is_protocol_error: impl Fn(&E) -> bool,
    mut sleep: impl FnMut(Duration),
) -> Result<(), E> {
    let mut retries = 0;
    loop {
        match attempt() {
            Ok(()) => return Ok(()),
            Err(error) if is_protocol_error(&error) && retries < SET_INTERFACE_MAX_RETRIES => {
                retries += 1;
                let delay = Duration::from_millis(5 << (retries - 1));
                log_warn!(
                    "[USB] SET_INTERFACE protocol error ({error}); retry {retries}/{SET_INTERFACE_MAX_RETRIES} in {} ms",
                    delay.as_millis()
                );
                sleep(delay);
            }
            Err(error) => return Err(error),
        }
    }
}

pub(super) const USBDEVFS_CONTROL: IoctlRequest = ioctl_nr::<UsbfsControlTransfer>(true, true, 0);
pub(super) const USBDEVFS_SETINTERFACE: IoctlRequest =
    ioctl_nr::<UsbfsSetInterface>(true, false, 4);

/// `USBDEVFS_MAXDRIVERNAME` in linux/usbdevice_fs.h.
const USBDEVFS_MAXDRIVERNAME: usize = 255;

/// `struct usbdevfs_getdriver` in linux/usbdevice_fs.h: the interface number
/// in, the name of the driver bound to it out.
#[repr(C)]
struct UsbfsGetDriver {
    interface: libc::c_uint,
    driver: [u8; USBDEVFS_MAXDRIVERNAME + 1],
}

/// `_IOW('U', 8, struct usbdevfs_getdriver)` in linux/usbdevice_fs.h.
const USBDEVFS_GETDRIVER: IoctlRequest = ioctl_nr::<UsbfsGetDriver>(false, true, 8);
// The kernel's value: (1 << 30) | (260 << 16) | ('U' << 8) | 8.
// `IoctlRequest` is `u64` on Linux glibc and `c_int` on Android, so the cast
// is redundant on one target only.
#[cfg(any(target_os = "linux", target_os = "android"))]
#[allow(clippy::unnecessary_cast)]
const _: () = assert!(USBDEVFS_GETDRIVER as u64 == 0x4104_5508);

/// The NUL-terminated name the kernel copied (`strscpy` in `proc_getdriver`),
/// or `None` when it has no terminator or is not UTF-8.
fn decode_driver_name(raw: &[u8]) -> Option<String> {
    let end = raw.iter().position(|&byte| byte == 0)?;
    std::str::from_utf8(&raw[..end]).ok().map(str::to_owned)
}

/// `ENODATA` is the kernel's "no driver bound" (`proc_getdriver` in
/// drivers/usb/core/devio.c); every other failure stays an error.
fn interface_driver_outcome(result: std::io::Result<&[u8]>) -> std::io::Result<Option<String>> {
    match result {
        Ok(raw) => decode_driver_name(raw)
            .map(Some)
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidData)),
        Err(error) if error.raw_os_error() == Some(libc::ENODATA) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The kernel driver bound to USB interface `interface`, asked with
/// `USBDEVFS_GETDRIVER` on the usbfs descriptor `fd`: `Ok(Some(name))`, such as
/// `"snd-usb-audio"` or `"usbfs"` (any usbfs connection's claim, another
/// process's included), `Ok(None)` when no driver is bound, or the error when
/// the kernel or the platform's policy refuses the request. The request reads
/// state only; it needs no claim. Off Linux and Android it is `Unsupported`.
///
/// An Android host uses it before taking an interface it did not claim with
/// `claimInterface(force = true)`, which unbinds whatever driver holds it.
pub fn usbfs_interface_driver(fd: RawFd, interface: u8) -> std::io::Result<Option<String>> {
    if !cfg!(any(target_os = "linux", target_os = "android")) {
        return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
    }
    let mut request = UsbfsGetDriver {
        interface: libc::c_uint::from(interface),
        driver: [0; USBDEVFS_MAXDRIVERNAME + 1],
    };
    // SAFETY: `request` is a live, correctly laid out usbdevfs_getdriver that
    // the kernel reads and writes only for the duration of the call.
    let result = unsafe { libc::ioctl(fd, USBDEVFS_GETDRIVER, &mut request) };
    interface_driver_outcome(if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(&request.driver)
    })
}

impl From<IdleLock> for ClaimedHandle {
    fn from(value: IdleLock) -> Self {
        Self {
            #[cfg(target_os = "macos")]
            owner: value.owner,
            itf_mode: ItfModeLease::new(),
            adc3_power: Adc3PowerLease::new(
                value.device_fd,
                Some(value.handle.clone()),
                value.fd_owner.clone(),
            ),
            device_fd: value.device_fd,
            context: value.context,
            handle: value.handle,
            claimed_interfaces: value.claimed_interfaces,
            active_interfaces: value.active_interfaces,
            fd_owner: value.fd_owner,
        }
    }
}

/// Owns the libusb handle and its wrapped descriptor for every native transfer.
/// Field order closes the handle before the descriptor.
pub(super) struct TransferOwner {
    handle: Arc<DeviceHandle<Context>>,
    _fd_owner: Option<Arc<OwnedUsbFd>>,
    #[cfg(target_os = "macos")]
    _darwin_owner: Option<Arc<DarwinOwner>>,
}
impl TransferOwner {
    pub(super) fn matches(&self, handle: &DeviceHandle<Context>) -> bool {
        self.handle.as_raw() == handle.as_raw()
    }
}

impl ClaimedHandle {
    pub(super) fn transfer_owner(&self) -> Arc<TransferOwner> {
        Arc::new(TransferOwner {
            handle: self.handle.clone(),
            _fd_owner: self.fd_owner.clone(),
            #[cfg(target_os = "macos")]
            _darwin_owner: self.owner.clone(),
        })
    }
    pub(super) fn into_idle_lock(self) -> IdleLock {
        IdleLock {
            #[cfg(target_os = "macos")]
            owner: self.owner,
            device_fd: self.device_fd,
            context: self.context,
            handle: self.handle,
            claimed_interfaces: self.claimed_interfaces,
            active_interfaces: self.active_interfaces,
            fd_owner: self.fd_owner,
        }
    }

    pub(super) fn ensure_interface_claimed(&self, interface_number: u8) -> Result<(), String> {
        if !self.claimed_interfaces.contains(&interface_number) {
            return Err(format!(
                "USB interface {} was not claimed by the host before Dac::open",
                interface_number
            ));
        }
        Ok(())
    }

    pub(super) fn set_alternate_setting(
        &self,
        interface_number: u8,
        alternate_setting: u8,
    ) -> Result<(), String> {
        let advertisement = self.alternate_advertisement(interface_number, alternate_setting)?;
        alternate_controls::set_alternate(
            &mut ClaimedAlternateBus(self),
            interface_number,
            alternate_setting,
            advertisement.as_ref(),
        )
    }

    /// Return false only for a well-formed Valid Alternate Settings reply that
    /// clears the alternate, before SET. A stalled or malformed reply, or a
    /// reserved bmControls pair, is only logged
    /// (`alternate_controls::live_availability`); a gone device and a failed
    /// SET_INTERFACE remain errors.
    pub(super) fn try_set_alternate_setting(
        &self,
        interface_number: u8,
        alternate_setting: u8,
    ) -> Result<bool, String> {
        let advertisement = self.alternate_advertisement(interface_number, alternate_setting)?;
        alternate_controls::select_alternate(
            &mut ClaimedAlternateBus(self),
            interface_number,
            alternate_setting,
            advertisement.as_ref(),
        )
    }

    /// SET_INTERFACE through the owning source, then the bookkeeping the
    /// hand-back reset relies on and the interface delay.
    fn send_set_interface(
        &self,
        interface_number: u8,
        alternate_setting: u8,
    ) -> Result<(), String> {
        let request = UsbfsSetInterface {
            interface: interface_number.into(),
            altsetting: alternate_setting.into(),
        };
        // Android's fd and our dup share the usbfs claims. libusb's own
        // per-handle claim table does not, so its alt-setting helper refuses
        // these interfaces. Use the same kernel ioctl Android uses instead.
        // Every SET_INTERFACE goes through here, so each one gets Linux's
        // -EPROTO retry (`set_interface_retrying`). usbfs reports the kernel
        // errno itself; libusb (the Darwin source) folds it into
        // LIBUSB_ERROR_IO.
        if let Some(fd) = self.device_fd.usbfs() {
            set_interface_retrying(
                || {
                    let result = unsafe { libc::ioctl(fd, USBDEVFS_SETINTERFACE, &request) };
                    if result < 0 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                },
                |error| error.raw_os_error() == Some(libc::EPROTO),
                thread::sleep,
            )
            .map_err(|error| error.to_string())?;
        } else {
            set_interface_retrying(
                || {
                    self.handle
                        .set_alternate_setting(interface_number, alternate_setting)
                },
                |error| *error == rusb::Error::Io,
                thread::sleep,
            )
            .map_err(|error| error.to_string())?;
        }
        // Record the successful SET_INTERFACE before any later check: callers'
        // rollback paths must reset this interface if one fails.
        let mut active = self.active_interfaces.lock();
        active.retain(|number| *number != interface_number);
        if alternate_setting != 0 {
            active.push(interface_number);
        }
        drop(active);
        itf_interface_delay(&self.handle.device(), interface_number);
        Ok(())
    }

    /// Inspect live availability without selecting an alternate setting.
    pub(super) fn alternate_is_available(
        &self,
        interface: u8,
        alternate: u8,
    ) -> Result<bool, String> {
        let advertisement = self.alternate_advertisement(interface, alternate)?;
        alternate_controls::live_availability(
            &mut ClaimedAlternateBus(self),
            interface,
            alternate,
            advertisement.as_ref(),
        )
    }

    /// The descriptors' standard-control advertisement for a non-zero
    /// AudioStreaming alternate; `None` for alternate 0 (always permitted,
    /// for recovery even after a control failure) and other interfaces.
    fn alternate_advertisement(
        &self,
        interface_number: u8,
        alternate_setting: u8,
    ) -> Result<Option<AlternateAdvertisement>, String> {
        self.ensure_interface_claimed(interface_number)?;
        if alternate_setting == 0 {
            return Ok(None);
        }
        let config = self
            .handle
            .device()
            .active_config_descriptor()
            .map_err(|error| format!("Cannot inspect streaming alternate: {error}"))?;
        let interface = config
            .interfaces()
            .find(|interface| interface.number() == interface_number)
            .ok_or_else(|| format!("USB interface {interface_number} disappeared"))?;
        let descriptor = interface
            .descriptors()
            .find(|descriptor| descriptor.setting_number() == alternate_setting)
            .ok_or_else(|| {
                format!(
                    "USB interface {interface_number} alternate {alternate_setting} disappeared"
                )
            })?;
        if descriptor.class_code() != 1 || descriptor.sub_class_code() != 2 {
            return Ok(None);
        }
        // Valid Alternate Settings describes the whole AS interface. A sibling
        // can advertise it even when this alternate omits its own control field.
        let sibling_valid = interface.descriptors().any(|sibling| {
            sibling.setting_number() != 0
                && sibling.setting_number() != alternate_setting
                && sibling.class_code() == 1
                && sibling.sub_class_code() == 2
                && sibling.protocol_code() == descriptor.protocol_code()
                && matches!(
                    alternate_controls::advertised_controls(
                        sibling.protocol_code(),
                        sibling.extra(),
                    ),
                    Ok(sibling_controls) if sibling_controls.valid
                )
        });
        Ok(Some(AlternateAdvertisement {
            own: alternate_controls::advertised_controls(
                descriptor.protocol_code(),
                descriptor.extra(),
            ),
            sibling_valid,
            declared: interface
                .descriptors()
                .map(|descriptor| descriptor.setting_number())
                .collect(),
        }))
    }

    fn read_alternate_control(
        &self,
        interface_number: u8,
        value: u16,
        response: &mut [u8],
    ) -> Result<usize, String> {
        let request = UsbfsControlTransfer {
            request_type: 0xa1,
            request: 0x01,
            value,
            index: u16::from(interface_number),
            length: response.len() as u16,
            timeout_ms: 1000,
            data: response.as_mut_ptr().cast(),
        };
        // Keep class requests on the owning usbfs fd, without another libusb
        // completion consumer or any write to the alternate-setting controls.
        let result = source_control(self.device_fd, Some(&self.handle), &request);
        itf_class_control_delay(&self.handle);
        let length = result.map_err(|error| {
            format!("USB interface {interface_number} alternate control {value:#06x}: {error}")
        })?;
        if length > response.len() {
            return Err("Alternate control response exceeds requested length".into());
        }
        Ok(length)
    }
}

/// The alternate-setting checks' requests on a claimed handle.
struct ClaimedAlternateBus<'a>(&'a ClaimedHandle);

impl AlternateBus for ClaimedAlternateBus<'_> {
    fn get_alternate_control(
        &mut self,
        interface: u8,
        value: u16,
        response: &mut [u8],
    ) -> Result<usize, String> {
        self.0.read_alternate_control(interface, value, response)
    }

    fn set_interface(&mut self, interface: u8, alternate: u8) -> Result<(), String> {
        self.0.send_set_interface(interface, alternate)
    }
}

pub(super) fn open_claimed_usb_handle(device: &UsbDevice) -> Result<ClaimedHandle, String> {
    if let Some(lock) = IDLE_LOCK.lock().take() {
        if lock.device_fd == device.fd {
            return Ok(lock.into());
        }
    }

    wrap_android_usb_handle(device)
}

/// Strict layout transactions must never replace the already retained owner.
pub(super) fn take_retained_usb_handle(
    device: &UsbDevice,
    expected_owner: Option<&Arc<DeviceHandle<Context>>>,
) -> Result<ClaimedHandle, String> {
    if !current_lock_requested_for_fd(device.fd) {
        return Err("constrained PCM requires a retained USB owner".into());
    }
    let mut idle = IDLE_LOCK.lock();
    let owner = take_matching_owner(&mut idle, |owner| {
        owner.device_fd == device.fd && retained_owner_matches(Some(&owner.handle), expected_owner)
    })
    .ok_or_else(|| "constrained PCM retained USB owner is unavailable or changed".to_owned())?;
    Ok(owner.into())
}

fn take_matching_owner<T>(slot: &mut Option<T>, matches: impl FnOnce(&T) -> bool) -> Option<T> {
    if slot.as_ref().is_some_and(matches) {
        slot.take()
    } else {
        None
    }
}

fn retained_owner_matches<T>(actual: Option<&Arc<T>>, expected: Option<&Arc<T>>) -> bool {
    actual.is_some()
        && expected.map_or(true, |expected| {
            actual.is_some_and(|actual| Arc::ptr_eq(actual, expected))
        })
}

pub(super) fn wrap_android_usb_handle(device: &UsbDevice) -> Result<ClaimedHandle, String> {
    #[cfg(target_os = "macos")]
    if let Some(owner) = &device.darwin {
        let handle = owner.handle.clone();
        let descriptor = handle
            .device()
            .device_descriptor()
            .map_err(|e| e.to_string())?;
        let revision = device_revision(&handle.device());
        crate::settings::install_descriptor_identity(
            descriptor.vendor_id(),
            descriptor.product_id(),
            revision,
        );
        return Ok(ClaimedHandle {
            owner: Some(owner.clone()),
            itf_mode: ItfModeLease::new(),
            adc3_power: Adc3PowerLease::new(
                device.fd,
                Some(handle.clone()),
                device._fd_owner.clone(),
            ),
            device_fd: device.fd,
            context: handle.device().context().clone(),
            handle,
            claimed_interfaces: Arc::clone(&device.claimed_interfaces),
            active_interfaces: Mutex::new(Vec::new()),
            fd_owner: device._fd_owner.clone(),
        });
    }
    prepare_direct_usb_libusb();

    let context =
        Context::new().map_err(|error| format!("Failed to create libusb context: {}", error))?;
    forward_libusb_warnings(&context);
    let handle = unsafe { context.open_device_with_fd(device.fd.usbfs().expect("usbfs source")) }
        .map_err(|error| format!("Failed to wrap USB file descriptor: {}", error))?;

    let handle = Arc::new(handle);
    let descriptor = handle
        .device()
        .device_descriptor()
        .map_err(|error| format!("Failed to read actual USB identity: {error}"))?;
    let revision = device_revision(&handle.device());
    crate::settings::install_descriptor_identity(
        descriptor.vendor_id(),
        descriptor.product_id(),
        revision,
    );
    Ok(ClaimedHandle {
        #[cfg(target_os = "macos")]
        owner: None,
        itf_mode: ItfModeLease::new(),
        adc3_power: Adc3PowerLease::new(device.fd, Some(handle.clone()), device._fd_owner.clone()),
        device_fd: device.fd,
        context,
        handle,
        claimed_interfaces: Arc::clone(&device.claimed_interfaces),
        active_interfaces: Mutex::new(Vec::new()),
        fd_owner: device._fd_owner.clone(),
    })
}

pub(super) fn cleanup_claimed_handle(
    claimed_handle: ClaimedHandle,
    active_interface: Option<u8>,
    keep_locked: bool,
) -> bool {
    let mut active = claimed_handle.active_interfaces.lock().clone();
    if let Some(interface_number) = active_interface {
        if !active.contains(&interface_number) {
            active.push(interface_number);
        }
    }
    let mut reset_ok = true;
    for interface_number in active.into_iter().rev() {
        if claimed_handle
            .set_alternate_setting(interface_number, 0)
            .is_err()
        {
            reset_ok = false;
        }
    }

    if reset_ok {
        if let Err(error) = claimed_handle.itf_mode.restore() {
            reset_ok = false;
            set_last_error(Some(format!("ITF PCM mode could not be restored: {error}")));
            log_warn!("[USB] ITF PCM recovery failed; releasing ownership: {error}");
        }
    } else {
        // Do not send vendor mode writes after an unconfirmed interface reset
        // or disconnect, including from the lease's Drop fallback.
        claimed_handle.itf_mode.disarm();
    }
    if reset_ok {
        if let Err(error) = claimed_handle.adc3_power.restore() {
            set_last_error(Some(format!("ADC3 power hand-back failed: {error}")));
            reset_ok = false;
        }
    } else {
        claimed_handle.adc3_power.disarm();
    }
    if reset_ok && keep_locked && current_lock_requested_for_fd(claimed_handle.device_fd) {
        *IDLE_LOCK.lock() = Some(claimed_handle.into_idle_lock());
    }
    reset_ok
}

#[cfg(target_os = "macos")]
fn host_usb_error(operation: impl Into<String>, error: rusb::Error) -> crate::Error {
    let kind = host_usb_failure_kind(error);
    crate::Error::HostUsb {
        operation: operation.into(),
        kind,
        detail: error.to_string(),
    }
}

#[cfg(target_os = "macos")]
fn host_usb_failure_kind(error: rusb::Error) -> crate::HostUsbFailureKind {
    match error {
        rusb::Error::Access => crate::HostUsbFailureKind::AccessDenied,
        rusb::Error::Busy => crate::HostUsbFailureKind::InUse,
        rusb::Error::NoDevice => crate::HostUsbFailureKind::DeviceLost,
        rusb::Error::NotSupported => crate::HostUsbFailureKind::NotSupported,
        _ => crate::HostUsbFailureKind::Other,
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn open_darwin_device(
    attachment: &crate::darwin_discovery::Attachment,
    config: &crate::DacConfig,
    allow_capture: bool,
    probe_capture_inputs: bool,
) -> Result<(UsbDevice, crate::DeviceInfo), crate::Error> {
    let usb = attachment.device();
    forward_libusb_warnings(usb.context());
    let before = usb.active_config_descriptor().map_err(|error| {
        crate::Error::Claim(format!("active configuration before claim: {error}"))
    })?;
    let expected = before.number();
    let handle = Arc::new(
        usb.open()
            .map_err(|error| host_usb_error("open USB attachment", error))?,
    );
    // Vendor admission is descriptor-only and retains its exact claim contract.
    let vendor_profile =
        vendor_pcm::discover(&handle, &before, resolve_device_speed(&handle.device()))
            .map_err(crate::Error::Claim)?;
    let interfaces = if let Some(profile) = vendor_profile {
        profile.claimed_interfaces()
    } else {
        scan::required_playback_claims(&before).map_err(crate::Error::Claim)?
    };
    let mut owner = DarwinOwner {
        handle: handle.clone(),
        claimed: Vec::new(),
        captured: false,
    };
    // Always try the ordinary claims first. Whole-device takeover is only a
    // recovery path for an explicit opt-in and an ownership/access failure.
    let claim_failure = interfaces.iter().copied().find_map(|interface| {
        log_info!("[USB] host_usb_claim phase=ordinary interface={interface} result=attempt");
        match handle.claim_interface(interface) {
            Ok(()) => {
                owner.claimed.push(interface);
                log_info!("[USB] host_usb_claim phase=ordinary interface={interface} result=success");
                None
            }
            Err(error) => {
                log_warn!("[USB] host_usb_claim phase=ordinary interface={interface} result=error kind={:?} detail={error}", host_usb_failure_kind(error));
                Some((interface, error))
            }
        }
    });
    if let Some((failed_interface, initial_error)) = claim_failure {
        if !allow_capture || !matches!(initial_error, rusb::Error::Access | rusb::Error::Busy) {
            return Err(host_usb_error(
                format!("ordinary claim USB interface {failed_interface}"),
                initial_error,
            ));
        }
        // Never detach while any successful ordinary claim remains. Keep failed
        // releases in the owner so Drop will still attempt to return them.
        let mut rollback_failure = None;
        for index in (0..owner.claimed.len()).rev() {
            let interface = owner.claimed[index];
            log_info!("[USB] host_usb_claim phase=rollback interface={interface} result=attempt");
            match handle.release_interface(interface) {
                Ok(()) => {
                    owner.claimed.remove(index);
                    log_info!(
                        "[USB] host_usb_claim phase=rollback interface={interface} result=success"
                    );
                }
                Err(error) => {
                    log_error!("[USB] host_usb_claim phase=rollback interface={interface} result=error kind={:?} detail={error}", host_usb_failure_kind(error));
                    if rollback_failure.is_none() {
                        rollback_failure = Some((interface, error));
                    }
                }
            }
        }
        if let Some((interface, error)) = rollback_failure {
            return Err(crate::Error::HostUsb {
                operation: format!("rollback USB interface {interface} after ordinary claim {failed_interface} failed"),
                kind: host_usb_failure_kind(error),
                detail: format!("rollback: {error}; original claim: {initial_error}"),
            });
        }
        log_info!("[USB] host_usb_claim phase=capture interface={failed_interface} result=attempt scope=whole_device");
        if let Err(error) = handle.detach_kernel_driver(failed_interface) {
            log_warn!(
                "[USB] host_usb_claim phase=capture result=error kind={:?} detail={error}",
                host_usb_failure_kind(error)
            );
            return Err(crate::Error::HostUsb {
                operation: "whole-device kernel capture (may require root or Apple's device-access entitlement)".into(),
                kind: host_usb_failure_kind(error),
                detail: format!("capture: {error}; original claim interface {failed_interface}: {initial_error}"),
            });
        }
        owner.captured = true;
        log_info!("[USB] host_usb_claim phase=capture result=success scope=whole_device");
        let after_capture = handle
            .device()
            .active_config_descriptor()
            .map_err(|error| {
                crate::Error::Claim(format!("active configuration after capture: {error}"))
            })?;
        if after_capture.number() != expected {
            return Err(crate::Error::Claim(format!(
                "active configuration changed from {expected} to {} during capture",
                after_capture.number()
            )));
        }
        let captured_descriptor = handle
            .device()
            .device_descriptor()
            .map_err(|e| crate::Error::Claim(format!("USB identity after capture: {e}")))?;
        if captured_descriptor.vendor_id() != attachment.evidence.vendor_id
            || captured_descriptor.product_id() != attachment.evidence.product_id
        {
            return Err(crate::Error::Claim(
                "USB identity changed during whole-device capture".into(),
            ));
        }
        if let Some(original) = vendor_profile {
            if vendor_pcm::discover(
                &handle,
                &after_capture,
                resolve_device_speed(&handle.device()),
            )
            .map_err(crate::Error::Claim)?
                != Some(original)
            {
                return Err(crate::Error::Claim(
                    "vendor PCM profile changed during whole-device capture".into(),
                ));
            }
        } else if scan::required_playback_claims(&after_capture).map_err(crate::Error::Claim)?
            != interfaces
        {
            return Err(crate::Error::Claim(
                "required playback claims changed during whole-device capture".into(),
            ));
        }
        for &interface in &interfaces {
            log_info!("[USB] host_usb_claim phase=reclaim interface={interface} result=attempt");
            match handle.claim_interface(interface) {
                Ok(()) => {
                    owner.claimed.push(interface);
                    log_info!(
                        "[USB] host_usb_claim phase=reclaim interface={interface} result=success"
                    );
                }
                Err(error) => {
                    log_warn!("[USB] host_usb_claim phase=reclaim interface={interface} result=error kind={:?} detail={error}", host_usb_failure_kind(error));
                    return Err(crate::Error::HostUsb { operation: format!("claim USB interface {interface} after capture"), kind: host_usb_failure_kind(error), detail: format!("reclaim: {error}; original claim interface {failed_interface}: {initial_error}") });
                }
            }
        }
    }
    let actual = handle
        .device()
        .active_config_descriptor()
        .map_err(|error| {
            crate::Error::Claim(format!("active configuration after claim: {error}"))
        })?;
    if actual.number() != expected {
        return Err(crate::Error::Claim(format!(
            "active configuration changed from {expected} to {} during claim",
            actual.number()
        )));
    }
    let descriptor = handle
        .device()
        .device_descriptor()
        .map_err(|error| crate::Error::Claim(format!("device descriptor after claim: {error}")))?;
    let product_name = handle
        .read_product_string_ascii(&descriptor)
        .unwrap_or_else(|_| {
            format!(
                "USB DAC {:04x}:{:04x}",
                descriptor.vendor_id(),
                descriptor.product_id()
            )
        });
    let manufacturer = handle.read_manufacturer_string_ascii(&descriptor).ok();
    // Settings and descriptor-backed quirks must match registration before
    // asking for optional topology. Base AudioControl claims are already held.
    let preliminary = crate::DeviceInfo::new(
        descriptor.vendor_id(),
        descriptor.product_id(),
        product_name.clone(),
    );
    crate::settings::install(crate::settings::Settings::for_device(
        config.clone(),
        &preliminary,
    ));
    let revision = device_revision(&handle.device());
    crate::settings::install_descriptor_identity(
        descriptor.vendor_id(),
        descriptor.product_id(),
        revision,
    );
    if descriptor.vendor_id() != attachment.evidence.vendor_id
        || descriptor.product_id() != attachment.evidence.product_id
    {
        return Err(crate::Error::Claim(
            "USB identity changed during capture or claim".into(),
        ));
    }
    if let Some(original) = vendor_profile {
        let now = vendor_pcm::discover(&handle, &actual, resolve_device_speed(&handle.device()))
            .map_err(crate::Error::Claim)?;
        if now != Some(original) {
            return Err(crate::Error::Claim(
                "vendor PCM profile changed during capture or claim".into(),
            ));
        }
    } else if scan::required_playback_claims(&actual).map_err(crate::Error::Claim)? != interfaces {
        return Err(crate::Error::Claim(
            "required playback claims changed during capture or claim".into(),
        ));
    }
    let mut unavailable_feedback = Vec::new();
    if vendor_profile.is_none() {
        let feedback = scan::structural_feedback_interfaces(
            &actual,
            &handle,
            resolve_device_speed(&handle.device()),
            &owner.claimed,
        );
        let routing = routing_hw::scarlett_claim_interface(
            &actual,
            descriptor.vendor_id(),
            descriptor.product_id(),
        );
        for interface in scan::optional_playback_claims(&interfaces, &feedback, routing) {
            log_info!("[USB] host_usb_claim phase=optional interface={interface} result=attempt");
            match handle.claim_interface(interface) {
                Ok(()) => {
                    owner.claimed.push(interface);
                    log_info!(
                        "[USB] host_usb_claim phase=optional interface={interface} result=success"
                    );
                }
                Err(error) => {
                    log_warn!("[USB] host_usb_claim phase=optional interface={interface} result=error kind={:?} detail={error}", host_usb_failure_kind(error));
                    if error == rusb::Error::NoDevice {
                        return Err(host_usb_error(
                            format!("claim optional USB interface {interface}"),
                            error,
                        ));
                    }
                    if feedback.contains(&interface) {
                        unavailable_feedback.push(interface);
                    }
                }
            }
        }
        // Only report a denied interface if it is still on the final strict allowlist.
        let final_feedback = scan::structural_feedback_interfaces(
            &actual,
            &handle,
            resolve_device_speed(&handle.device()),
            &owner.claimed,
        );
        unavailable_feedback.retain(|id| final_feedback.contains(id));
    }
    if probe_capture_inputs {
        let mut input_interfaces: Vec<u8> = actual
            .interfaces()
            .flat_map(|interface| interface.descriptors())
            .filter(|alt| {
                alt.class_code() == USB_CLASS_AUDIO
                    && alt.sub_class_code() == USB_SUBCLASS_AUDIOSTREAMING
                    && alt.endpoint_descriptors().any(|ep| {
                        ep.direction() == Direction::In
                            && ep.transfer_type() == TransferType::Isochronous
                            && matches!(ep.usage_type(), UsageType::Data | UsageType::FeedbackData)
                    })
            })
            .map(|alt| alt.interface_number())
            .collect();
        input_interfaces.sort_unstable();
        input_interfaces.dedup();
        for interface in input_interfaces {
            if owner.claimed.contains(&interface) {
                log_info!("[USB] host_usb_capture_probe interface={interface} result=already_held");
                continue;
            }
            log_info!("[USB] host_usb_capture_probe interface={interface} result=attempt");
            match handle.claim_interface(interface) {
                Ok(()) => {
                    owner.claimed.push(interface);
                    log_info!("[USB] host_usb_capture_probe interface={interface} result=success");
                    match handle.release_interface(interface) {
                        Ok(()) => {
                            owner.claimed.retain(|id| *id != interface);
                            log_info!("[USB] host_usb_capture_probe interface={interface} result=released");
                        }
                        Err(error) => {
                            log_error!("[USB] host_usb_capture_probe interface={interface} result=release_error kind={:?} detail={error}", host_usb_failure_kind(error));
                            return Err(host_usb_error(
                                format!("release capture probe interface {interface}"),
                                error,
                            ));
                        }
                    }
                }
                Err(error) => {
                    log_warn!("[USB] host_usb_capture_probe interface={interface} result=error kind={:?} detail={error}", host_usb_failure_kind(error));
                    if error == rusb::Error::NoDevice {
                        return Err(host_usb_error(
                            format!("claim capture probe interface {interface}"),
                            error,
                        ));
                    }
                }
            }
        }
    }
    let final_config = handle.device().active_config_descriptor().map_err(|e| {
        crate::Error::Claim(format!("active configuration after optional claims: {e}"))
    })?;
    if final_config.number() != expected {
        return Err(crate::Error::Claim(
            "active configuration changed during optional claims".into(),
        ));
    }
    let mut info = crate::DeviceInfo::new(
        descriptor.vendor_id(),
        descriptor.product_id(),
        product_name.clone(),
    )
    .with_claimed_interfaces(owner.claimed.clone());
    info.unavailable_feedback_interfaces = unavailable_feedback;
    info.configuration_id = Some(expected);
    info.manufacturer_name = manufacturer;
    let owner = Arc::new(owner);
    let device = UsbDevice {
        fd: DeviceKey::Darwin(usb.as_raw() as usize),
        darwin: Some(owner.clone()),
        _fd_owner: None,
        claimed_interfaces: owner.claimed.clone().into(),
        vendor_id: descriptor.vendor_id(),
        product_id: descriptor.product_id(),
        product_name,
        device_name: None,
    };
    Ok((device, info))
}

#[cfg(test)]
mod descriptor_revision_tests {
    use super::*;

    fn descriptor(bcd_device: u16) -> libusb1_sys::libusb_device_descriptor {
        libusb1_sys::libusb_device_descriptor {
            bLength: 18,
            bDescriptorType: 1,
            bcdUSB: 0x0200,
            bDeviceClass: 0,
            bDeviceSubClass: 0,
            bDeviceProtocol: 0,
            bMaxPacketSize0: 64,
            idVendor: 0x16d0,
            idProduct: 0x071a,
            bcdDevice: bcd_device,
            iManufacturer: 0,
            iProduct: 0,
            iSerialNumber: 0,
            bNumConfigurations: 1,
        }
    }

    // LIFE-7: the revision is the raw bcdDevice, including high-byte nibbles
    // of 0xA-0xF that rusb's decimal Version cannot carry.
    #[test]
    fn bcd_device_is_read_raw() {
        for bcd in [0x0A00, 0x1A2B, 0xFFFF, 0x0199, 0x019b, 0x0203, 0x1000, 0] {
            assert_eq!(descriptor_revision(&descriptor(bcd)), bcd, "{bcd:#06x}");
        }
    }
}

#[cfg(test)]
mod set_interface_retry_tests {
    use super::*;
    use std::cell::RefCell;

    fn eproto() -> std::io::Error {
        std::io::Error::from_raw_os_error(libc::EPROTO)
    }

    fn is_eproto(error: &std::io::Error) -> bool {
        error.raw_os_error() == Some(libc::EPROTO)
    }

    /// A fake SET_INTERFACE that answers with `script` in order, then succeeds.
    fn run(script: Vec<std::io::Error>) -> (Result<(), std::io::Error>, usize, Vec<u64>) {
        let script = RefCell::new(script.into_iter());
        let attempts = RefCell::new(0usize);
        let mut sleeps = Vec::new();
        let result = set_interface_retrying(
            || {
                *attempts.borrow_mut() += 1;
                script.borrow_mut().next().map_or(Ok(()), Err)
            },
            is_eproto,
            |delay| sleeps.push(delay.as_millis() as u64),
        );
        let attempts = *attempts.borrow();
        (result, attempts, sleeps)
    }

    // endpoint.c:937-947: -EPROTO is retried after msleep(5 * (1 << (retries - 1))).
    #[test]
    fn a_device_that_fails_twice_with_a_protocol_error_is_set_on_the_third_attempt() {
        let (result, attempts, sleeps) = run(vec![eproto(), eproto()]);
        assert!(result.is_ok());
        assert_eq!(attempts, 3);
        assert_eq!(sleeps, vec![5, 10]);
    }

    #[test]
    fn five_retries_with_doubling_backoff_then_the_protocol_error_is_returned() {
        let (result, attempts, sleeps) = run((0..6).map(|_| eproto()).collect());
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EPROTO));
        assert_eq!(attempts, 1 + SET_INTERFACE_MAX_RETRIES as usize);
        assert_eq!(sleeps, vec![5, 10, 20, 40, 80]);
    }

    #[test]
    fn a_gone_device_or_unknown_alternate_is_never_retried() {
        for errno in [
            libc::ENODEV,
            libc::EINVAL,
            libc::ENOENT,
            libc::EBUSY,
            libc::ETIMEDOUT,
        ] {
            let (result, attempts, sleeps) = run(vec![std::io::Error::from_raw_os_error(errno)]);
            assert_eq!(result.unwrap_err().raw_os_error(), Some(errno));
            assert_eq!(attempts, 1, "errno {errno}");
            assert!(sleeps.is_empty());
        }
    }

    #[test]
    fn a_first_attempt_that_succeeds_sleeps_nothing() {
        let (result, attempts, sleeps) = run(Vec::new());
        assert!(result.is_ok());
        assert_eq!(attempts, 1);
        assert!(sleeps.is_empty());
    }
}

#[cfg(test)]
mod interface_driver_tests {
    use super::*;

    fn raw(name: &[u8]) -> [u8; USBDEVFS_MAXDRIVERNAME + 1] {
        let mut buffer = [0xAAu8; USBDEVFS_MAXDRIVERNAME + 1];
        buffer[..name.len()].copy_from_slice(name);
        buffer
    }

    // linux/usbdevice_fs.h: struct usbdevfs_getdriver { unsigned int interface; char driver[256]; }.
    #[test]
    fn the_request_has_the_kernel_layout() {
        assert_eq!(std::mem::size_of::<UsbfsGetDriver>(), 4 + 256);
        assert_eq!(std::mem::offset_of!(UsbfsGetDriver, driver), 4);
    }

    // USBDEVFS_GETDRIVER is _IOW('U', 8, struct usbdevfs_getdriver).
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    #[allow(clippy::unnecessary_cast)] // u64 on Linux glibc, c_int on Android
    fn the_request_number_is_usbdevfs_getdriver() {
        assert_eq!(USBDEVFS_GETDRIVER as u64, 0x4104_5508);
    }

    #[test]
    fn the_name_is_read_up_to_its_terminator() {
        assert_eq!(
            decode_driver_name(&raw(b"snd-usb-audio\0")).as_deref(),
            Some("snd-usb-audio")
        );
        assert_eq!(
            decode_driver_name(&raw(b"usbfs\0")).as_deref(),
            Some("usbfs")
        );
        assert_eq!(decode_driver_name(&raw(b"\0")).as_deref(), Some(""));
    }

    #[test]
    fn an_unterminated_or_non_utf8_name_is_not_trusted() {
        assert_eq!(
            decode_driver_name(&[b'x'; USBDEVFS_MAXDRIVERNAME + 1]),
            None
        );
        assert_eq!(decode_driver_name(&raw(b"\xff\xfe\0")), None);
    }

    // drivers/usb/core/devio.c proc_getdriver: -ENODATA when no driver is bound.
    #[test]
    fn no_bound_driver_is_none_and_other_errors_stay_errors() {
        let none = interface_driver_outcome(Err(std::io::Error::from_raw_os_error(libc::ENODATA)));
        assert!(matches!(none, Ok(None)));
        let bound = interface_driver_outcome(Ok(&raw(b"usbfs\0")));
        assert_eq!(bound.unwrap().as_deref(), Some("usbfs"));
        let refused =
            interface_driver_outcome(Err(std::io::Error::from_raw_os_error(libc::EACCES)));
        assert_eq!(refused.unwrap_err().raw_os_error(), Some(libc::EACCES));
        let garbled = interface_driver_outcome(Ok(&[b'x'; USBDEVFS_MAXDRIVERNAME + 1]));
        assert_eq!(garbled.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_descriptor_that_is_not_usbfs_never_names_a_driver() {
        assert!(usbfs_interface_driver(-1, 0).is_err());
    }
}

#[cfg(test)]
mod strict_owner_tests {
    #[test]
    fn missing_or_replaced_owner_is_refused_before_take() {
        use super::retained_owner_matches;
        use std::sync::Arc;
        let first = Arc::new(7);
        let replacement = Arc::new(7);
        assert!(!retained_owner_matches(None, Some(&first)));
        assert!(!retained_owner_matches(Some(&replacement), Some(&first)));
        assert!(retained_owner_matches(Some(&first), Some(&first)));
        assert!(retained_owner_matches(Some(&first), None));
        let mut slot = Some(8);
        assert_eq!(
            super::take_matching_owner(&mut slot, |owner| *owner == 7),
            None
        );
        assert_eq!(slot, Some(8));
        assert_eq!(
            super::take_matching_owner(&mut slot, |owner| *owner == 8),
            Some(8)
        );
        assert_eq!(slot, None);
    }
}
