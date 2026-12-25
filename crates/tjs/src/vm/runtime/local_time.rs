//! The platform's local-time conversion, owned by the script VM's FFI layer.
//!
//! Reading a clock instant asks the platform for the offset in force at that
//! instant; writing a set of civil fields asks it for the epoch second those
//! fields name at the zone's standard offset. They are two named operations
//! because they answer different questions: a daylight-saving zone reports
//! its daylight-saving offset on a read and its standard offset on a write.

#![allow(unsafe_code)]

/// The failure of a local-time conversion.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum LocalTimeError {
    /// The instant does not fit the platform's `time_t`.
    #[error("instant outside the platform clock")]
    Instant,
    /// The platform could not resolve the system zone.
    #[error("the system zone cannot be read")]
    Zone,
    /// The offset the platform reported does not fit the epoch's seconds.
    #[error("zone offset outside the clock range")]
    Offset,
    /// The platform refused the field set, including the -1 second.
    #[error("the fields name no instant")]
    Fields,
}

/// The civil fields a local clock shows.
///
/// The month is counted from zero for January, and the day from one. The
/// conversion normalises a field outside its usual range.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LocalFields {
    /// The civil year.
    pub year: i32,
    /// The month, from zero for January through eleven for December.
    pub month: i32,
    /// The day of the month, from one.
    pub day: i32,
    /// The hour of the day, from zero through twenty-three.
    pub hour: i32,
    /// The minute of the hour, from zero through fifty-nine.
    pub minute: i32,
    /// The second of the minute, from zero through fifty-nine.
    pub second: i32,
}

/// The offset east of UTC in force at `seconds`.
///
/// # Errors
///
/// [`LocalTimeError`] when the instant does not fit the platform's clock or
/// the zone cannot be read.
pub fn offset_at(seconds: i64) -> Result<i64, LocalTimeError> {
    let value: libc::time_t = narrow(seconds).map_err(|_| LocalTimeError::Instant)?;
    let mut local = empty_tm();
    // SAFETY: `value` is a live `time_t` and `local` is a writable `tm` that
    // this function zero-initialised. `localtime_r` retains neither pointer,
    // and a null result means it wrote no answer, so `tm_gmtoff` is copied
    // only after the result is checked.
    let result = unsafe { libc::localtime_r(&value, &mut local) };
    if result.is_null() {
        return Err(LocalTimeError::Zone);
    }
    widen(local.tm_gmtoff).map_err(|_| LocalTimeError::Offset)
}

/// The civil fields and daylight-saving flag of the local clock at `seconds`.
///
/// # Errors
///
/// [`LocalTimeError`] when the instant does not fit the platform's clock or
/// the zone cannot be read.
pub fn fields_and_isdst_at(seconds: i64) -> Result<(LocalFields, i32), LocalTimeError> {
    let value: libc::time_t = narrow(seconds).map_err(|_| LocalTimeError::Instant)?;
    let mut local = empty_tm();
    // SAFETY: `value` is a live `time_t` and `local` is a writable `tm` that
    // this function zero-initialised. `localtime_r` retains neither pointer,
    // and the fields are copied only after its result is checked.
    let result = unsafe { libc::localtime_r(&value, &mut local) };
    if result.is_null() {
        return Err(LocalTimeError::Zone);
    }
    Ok((
        LocalFields {
            year: local.tm_year.wrapping_add(1900),
            month: local.tm_mon,
            day: local.tm_mday,
            hour: local.tm_hour,
            minute: local.tm_min,
            second: local.tm_sec,
        },
        local.tm_isdst,
    ))
}

/// The epoch second `fields` name with the daylight-saving flag `isdst`.
///
/// # Errors
///
/// [`LocalTimeError`] when the fields do not fit the platform's clock or
/// the platform refuses them.
pub fn epoch_with_isdst(fields: &LocalFields, isdst: i32) -> Result<i64, LocalTimeError> {
    let mut value = empty_tm();
    value.tm_sec = fields.second;
    value.tm_min = fields.minute;
    value.tm_hour = fields.hour;
    value.tm_mday = fields.day;
    value.tm_mon = fields.month;
    value.tm_year = fields.year.wrapping_sub(1900);
    value.tm_isdst = isdst;
    // SAFETY: `value` is a writable `tm` fully initialised by this function.
    // `mktime` normalises it in place and retains no pointer; the returned
    // second is copied before the struct goes out of scope. A -1 result is
    // the platform's refusal.
    let seconds = unsafe { libc::mktime(&mut value) };
    if seconds == -1 {
        return Err(LocalTimeError::Fields);
    }
    widen(seconds).map_err(|_| LocalTimeError::Instant)
}

/// The epoch second `fields` name at the zone's standard offset.
///
/// The platform call receives a zero daylight-saving flag: a field set is
/// placed at the zone's standard offset even when the instant it names would
/// be read back at a daylight-saving offset.
///
/// # Errors
///
/// [`LocalTimeError`] when the fields do not fit the platform's clock or the
/// platform refuses them.
pub fn standard_epoch(fields: &LocalFields) -> Result<i64, LocalTimeError> {
    epoch_with_isdst(fields, 0)
}

/// Narrows a VM second count to the platform's `time_t`.
///
/// The generic conversion keeps the range check on targets whose `time_t` is
/// narrower than the VM's seconds, and stays a widening-safe assignment on
/// targets where the two types are the same.
fn narrow<T: TryFrom<i64>>(value: i64) -> Result<T, ()> {
    T::try_from(value).map_err(|_| ())
}

/// Widens a platform integer to the VM's 64-bit seconds.
///
/// Both `time_t` and `tm_gmtoff` are target-dependent widths; the generic
/// conversion checks the range where they are narrower and copies the value
/// where they are already 64 bits.
fn widen<T: TryInto<i64>>(value: T) -> Result<i64, ()> {
    value.try_into().map_err(|_| ())
}

/// A zeroed `tm` the conversion calls may fill.
fn empty_tm() -> libc::tm {
    libc::tm {
        tm_sec: 0,
        tm_min: 0,
        tm_hour: 0,
        tm_mday: 0,
        tm_mon: 0,
        tm_year: 0,
        tm_wday: 0,
        tm_yday: 0,
        tm_isdst: 0,
        tm_gmtoff: 0,
        tm_zone: std::ptr::null(),
    }
}
