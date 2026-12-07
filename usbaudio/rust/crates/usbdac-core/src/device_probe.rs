//! A diagnostic look at a DAC that may have stopped responding.
//!
//! After a stream fails, a support report needs to tell apart three states
//! that look the same from the stream: the DAC's clock lost lock after a rate
//! change, the audio function wedged while the device still answers, or the
//! whole device stopped answering USB. [`crate::Dac::probe`] asks the device
//! directly, with short timeouts, and times every request.

/// The outcome of one diagnostic request.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeOutcome<T> {
    /// How long the request took. A timeout shows up as roughly its limit.
    pub elapsed_us: u64,
    pub result: Result<T, String>,
}

impl<T> ProbeOutcome<T> {
    pub(crate) fn time(request: impl FnOnce() -> Result<T, String>) -> Self {
        let started = std::time::Instant::now();
        let result = request();
        Self {
            elapsed_us: started.elapsed().as_micros() as u64,
            result,
        }
    }
}

/// What the device answered, request by request.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct DeviceProbe {
    /// Standard GET_STATUS to the device (USB 2.0 §9.4.5): whether it
    /// answers on endpoint 0 at all.
    pub device_status: ProbeOutcome<u16>,
    /// GET_DESCRIPTOR(DEVICE), all 18 bytes (USB 2.0 §9.4.3): the identity
    /// the device reports now, which changes if it re-enumerated as
    /// something else.
    pub device_descriptor: ProbeOutcome<Vec<u8>>,
    /// The clock's current sampling frequency: the Clock Source's
    /// SAM_FREQ_CONTROL (UAC 2.0 §5.2.5.1.1) or the UAC1 endpoint's
    /// sampling frequency. `None` when no format was given.
    pub sample_rate_hz: Option<ProbeOutcome<u32>>,
    /// The Clock Source's CLOCK_VALID_CONTROL (UAC 2.0 §5.2.5.1.2). `None`
    /// when no format was given or the format has no Clock Source (UAC1).
    pub clock_valid: Option<ProbeOutcome<bool>>,
}
