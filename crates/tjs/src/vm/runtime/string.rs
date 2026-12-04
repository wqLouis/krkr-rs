//! The string a script's text values are.
//!
//! A script string is a sequence of UTF-16 code units, and its length is the
//! number of code units: a character outside the basic plane takes two of
//! them, and a lone surrogate takes one. A value is immutable and owns its
//! storage behind a shared handle, so cloning a value never copies the units.
//!
//! # The zero code unit
//!
//! A value's text ends at the first zero code unit. A script string cannot
//! carry a zero — the escape that writes one ends the text it was written in
//! — and every construction here applies that rule, so the length, the
//! units, the comparison and the hash all agree.
//!
//! # Comparison
//!
//! Two values compare by code unit, in order, and the case is not folded:
//! `"A"` sorts before `"a"`, and a text that is a prefix of a longer one
//! sorts first.
//!
//! # Messages
//!
//! [`fmt::Display`] writes the text with a lone surrogate shown as the
//! replacement character, because a message is a sequence of characters and
//! cannot hold half of a pair. [`fmt::Debug`] writes such a code unit as its
//! escape, and [`TjsString::as_utf16`] hands the units back unchanged, so no
//! caller has to lose one.

use std::cell::Cell;
use std::cmp::Ordering;
use std::fmt;
use std::fmt::Write as _;
use std::rc::Rc;

use super::number::{self, Number, NumberError};

/// Maximum number of UTF-16 code units stored inline inside [`TjsText`].
const INLINE_CAP: usize = 24;

/// Cached number state: not yet parsed.
const NUM_UNPARSED: u8 = 0;
/// Cached number state: parsed as an integer.
const NUM_INTEGER: u8 = 1;
/// Cached number state: parsed as a real.
const NUM_REAL: u8 = 2;
/// Cached number state: text does not begin with a number.
const NUM_NOT_A_NUMBER: u8 = 3;

/// Two-digit ASCII decimal table for fast integer formatting.
const DEC_DIGITS: [u8; 200] = *b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

/// A script string: an immutable sequence of UTF-16 code units.
#[derive(Clone)]
pub struct TjsString {
    /// The text, shared between the values that hold the same text.
    ///
    /// Always `Some` while the value is alive; taken only in [`Drop`] so a
    /// uniquely-owned short allocation can return to the thread-local pool.
    text: Option<Rc<TjsText>>,
}

const _: () = assert!(
    std::mem::size_of::<TjsString>() == std::mem::size_of::<Rc<TjsText>>(),
    "TjsString stays one pointer wide"
);

/// The code-unit storage of a [`TjsText`].
enum Storage {
    /// Short strings live inline in the shared allocation without a second heap
    /// indirection.
    Inline {
        /// Active length in code units (`<= INLINE_CAP`).
        len: u8,
        /// Inline code-unit buffer.
        units: [u16; INLINE_CAP],
    },
    /// Longer strings keep a boxed slice.
    Heap(Box<[u16]>),
}

/// The storage a text value shares: its code units, member hash, and cached
/// numeric parse.
struct TjsText {
    /// The member hash of the units, computed the first time a table files the
    /// value under it. Zero means uncomputed (the empty string also hashes to
    /// zero, and any non-empty hash of zero maps to `u32::MAX`).
    hash: Cell<u32>,
    /// Cached [`number::parse`] kind (`NUM_*`).
    num_tag: Cell<u8>,
    /// Cached [`number::parse`] payload (raw `i64` or `f64::to_bits()`).
    num_bits: Cell<u64>,
    /// The code units.
    storage: Storage,
}

impl TjsText {
    /// An empty text record.
    const fn empty() -> Self {
        Self {
            hash: Cell::new(0),
            num_tag: Cell::new(NUM_NOT_A_NUMBER),
            num_bits: Cell::new(0),
            storage: Storage::Inline {
                len: 0,
                units: [0; INLINE_CAP],
            },
        }
    }

    /// The stored UTF-16 code units.
    #[inline(always)]
    fn units(&self) -> &[u16] {
        match &self.storage {
            Storage::Inline { len, units } => &units[..usize::from(*len)],
            Storage::Heap(units) => units,
        }
    }
}

/// Two-slot thread-local cache for uniquely-owned inline [`TjsText`] blocks.
struct ShortPool {
    first: Cell<Option<Rc<TjsText>>>,
    second: Cell<Option<Rc<TjsText>>>,
}

impl ShortPool {
    const fn new() -> Self {
        Self {
            first: Cell::new(None),
            second: Cell::new(None),
        }
    }
}

thread_local! {
    /// Shared empty text so [`TjsString::new`] never allocates.
    static EMPTY_TEXT: Rc<TjsText> = Rc::new(TjsText::empty());
    /// Thread-local cache for uniquely-owned inline [`TjsText`] blocks.
    static SHORT_POOL: ShortPool = const { ShortPool::new() };
}

/// Returns a uniquely-owned inline text block to the thread-local cache.
#[inline(never)]
fn recycle_short(rc: Rc<TjsText>) {
    // During thread teardown TLS is already destroyed, so `try_with` returns
    // `Err` and the text deallocates normally.
    if SHORT_POOL
        .try_with(|pool| {
            if let Some(prev) = pool.first.replace(Some(rc)) {
                pool.second.set(Some(prev));
            }
        })
        .is_err()
    {}
}

/// Takes a recycled inline text block from the thread-local cache, if one is
/// available.
#[inline(always)]
fn take_short() -> Option<Rc<TjsText>> {
    SHORT_POOL.with(|pool| pool.first.take().or_else(|| pool.second.take()))
}

impl Drop for TjsString {
    #[inline(always)]
    fn drop(&mut self) {
        if let Some(rc) = self.text.take()
            && Rc::strong_count(&rc) == 1
            && matches!(rc.storage, Storage::Inline { .. })
        {
            recycle_short(rc);
        }
    }
}

/// Writes `value` in decimal UTF-16 into the end of `buffer` and returns the
/// filled slice.
#[inline(always)]
fn format_integer_units(value: i64, buffer: &mut [u16; 20]) -> &[u16] {
    let negative = value < 0;
    let mut magnitude = value.unsigned_abs();
    let mut at = buffer.len();
    while magnitude >= 100 {
        let pair = ((magnitude % 100) as usize) * 2;
        magnitude /= 100;
        at -= 2;
        buffer[at] = u16::from(DEC_DIGITS[pair]);
        buffer[at + 1] = u16::from(DEC_DIGITS[pair + 1]);
    }
    if magnitude >= 10 {
        let pair = (magnitude as usize) * 2;
        at -= 2;
        buffer[at] = u16::from(DEC_DIGITS[pair]);
        buffer[at + 1] = u16::from(DEC_DIGITS[pair + 1]);
    } else {
        at -= 1;
        buffer[at] = u16::from(b'0') + magnitude as u16;
    }
    if negative {
        at -= 1;
        buffer[at] = u16::from(b'-');
    }
    &buffer[at..]
}

impl TjsString {
    /// The empty string.
    #[inline]
    pub fn new() -> Self {
        Self {
            text: Some(EMPTY_TEXT.with(Rc::clone)),
        }
    }

    /// Borrows the underlying text record, returning the empty record if absent.
    #[inline(always)]
    fn inner(&self) -> Option<&TjsText> {
        self.text.as_deref()
    }

    /// Builds an inline [`TjsString`] of `len` units (`len <= INLINE_CAP`),
    /// reusing a cached allocation when available.
    #[inline(always)]
    fn build_inline(len: usize, fill: impl FnOnce(&mut [u16])) -> Self {
        if len == 0 {
            return Self::new();
        }
        if let Some(mut rc) = take_short()
            && let Some(text) = Rc::get_mut(&mut rc)
            && let Storage::Inline {
                len: slot_len,
                units,
            } = &mut text.storage
        {
            text.hash.set(0);
            text.num_tag.set(NUM_UNPARSED);
            *slot_len = len as u8;
            fill(&mut units[..len]);
            return Self { text: Some(rc) };
        }
        let mut units = [0u16; INLINE_CAP];
        fill(&mut units[..len]);
        Self {
            text: Some(Rc::new(TjsText {
                hash: Cell::new(0),
                num_tag: Cell::new(NUM_UNPARSED),
                num_bits: Cell::new(0),
                storage: Storage::Inline {
                    len: len as u8,
                    units,
                },
            })),
        }
    }

    /// The string of the given code units, cut at the first zero.
    fn from_units(units: &[u16]) -> Self {
        let end = units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units.len());
        Self::from_clean_units(&units[..end])
    }

    /// The string of code units known to contain no zero unit.
    #[inline]
    fn from_clean_units(units: &[u16]) -> Self {
        if units.len() <= INLINE_CAP {
            return Self::build_inline(units.len(), |dst| dst.copy_from_slice(units));
        }
        Self::from_shared(units.to_vec().into_boxed_slice())
    }

    /// The string of the given code units, cut at the first zero, taking the
    /// buffer the caller already owns.
    fn from_vec(mut units: Vec<u16>) -> Self {
        if let Some(end) = units.iter().position(|&unit| unit == 0) {
            units.truncate(end);
        }
        if units.len() <= INLINE_CAP {
            return Self::build_inline(units.len(), |dst| dst.copy_from_slice(&units));
        }
        Self::from_shared(units.into_boxed_slice())
    }

    /// The value of units the caller already owns.
    fn from_shared(units: Box<[u16]>) -> Self {
        if units.len() <= INLINE_CAP {
            return Self::build_inline(units.len(), |dst| dst.copy_from_slice(&units));
        }
        Self {
            text: Some(Rc::new(TjsText {
                hash: Cell::new(0),
                num_tag: Cell::new(NUM_UNPARSED),
                num_bits: Cell::new(0),
                storage: Storage::Heap(units),
            })),
        }
    }

    /// The number of code units.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.as_utf16().len()
    }

    /// Whether the value holds no code units.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.as_utf16().is_empty()
    }

    /// The code units.
    #[inline(always)]
    pub fn as_utf16(&self) -> &[u16] {
        match self.inner() {
            Some(text) => text.units(),
            None => &[],
        }
    }

    /// Whether the value is the text `text`, compared by code unit.
    ///
    /// A constant written as UTF-8 is compared with the value's units
    /// directly, so a member lookup does not encode the constant again.
    #[inline]
    pub fn eq_str(&self, text: &str) -> bool {
        let bytes = text.as_bytes();
        let value = self.as_utf16();
        if text.is_ascii() {
            return value.len() == bytes.len()
                && value
                    .iter()
                    .zip(bytes)
                    .all(|(&unit, &byte)| unit == u16::from(byte));
        }
        let mut units = value.iter().copied();
        for character in text.chars() {
            let mut encoded = [0u16; 2];
            for &unit in character.encode_utf16(&mut encoded).iter() {
                if units.next() != Some(unit) {
                    return false;
                }
            }
        }
        units.next().is_none()
    }

    /// The text with the text of `other` after it.
    pub fn concat(&self, other: &Self) -> Self {
        let left = self.as_utf16();
        if other.is_empty() {
            return self.clone();
        }
        let right = other.as_utf16();
        if left.is_empty() {
            return other.clone();
        }
        let total = left.len() + right.len();
        if total <= INLINE_CAP {
            return Self::build_inline(total, |dst| {
                dst[..left.len()].copy_from_slice(left);
                dst[left.len()..].copy_from_slice(right);
            });
        }
        // neither text holds a zero, so the joined text does not either, and
        // the length is known: the joined text is written once
        let mut units = Vec::with_capacity(total);
        units.extend_from_slice(left);
        units.extend_from_slice(right);
        Self::from_shared(units.into_boxed_slice())
    }

    /// The text with the decimal representation of `value` after it.
    #[inline]
    pub fn concat_integer(&self, value: i64) -> Self {
        let mut buffer = [0u16; 20];
        let digits = format_integer_units(value, &mut buffer);
        let left = self.as_utf16();
        let total = left.len() + digits.len();
        if total <= INLINE_CAP {
            return Self::build_inline(total, |dst| {
                dst[..left.len()].copy_from_slice(left);
                dst[left.len()..].copy_from_slice(digits);
            });
        }
        let mut units = Vec::with_capacity(total);
        units.extend_from_slice(left);
        units.extend_from_slice(digits);
        Self::from_shared(units.into_boxed_slice())
    }

    /// The decimal representation of `value` with `other` after it.
    #[inline]
    pub fn integer_concat(value: i64, other: &Self) -> Self {
        let mut buffer = [0u16; 20];
        let digits = format_integer_units(value, &mut buffer);
        let right = other.as_utf16();
        let total = digits.len() + right.len();
        if total <= INLINE_CAP {
            return Self::build_inline(total, |dst| {
                dst[..digits.len()].copy_from_slice(digits);
                dst[digits.len()..].copy_from_slice(right);
            });
        }
        let mut units = Vec::with_capacity(total);
        units.extend_from_slice(digits);
        units.extend_from_slice(right);
        Self::from_shared(units.into_boxed_slice())
    }

    /// The hash an object's member table buckets this text by.
    ///
    /// The value is the one an object's member lookup computes: a hash over
    /// the code units, and zero for the empty value. It is computed the first
    /// time the value is asked for it and kept from then on, so a text that no
    /// table files under a key never pays for it.
    #[inline(always)]
    pub fn member_hash(&self) -> u32 {
        let Some(text) = self.inner() else {
            return 0;
        };
        let cached = text.hash.get();
        if cached != 0 {
            return cached;
        }
        let hash = hash_units(text.units());
        text.hash.set(hash);
        hash
    }

    /// The decimal text of an integer, written into a stack buffer.
    fn from_integer(value: i64) -> Self {
        let mut buffer = [0u16; 20];
        let digits = format_integer_units(value, &mut buffer);
        Self::from_clean_units(digits)
    }

    /// The text as a script's escape rules write it.
    ///
    /// The control characters that have a named escape are written as that
    /// escape, the backslash and both quotes are escaped, and the other
    /// control code units are written in hexadecimal. A hexadecimal digit
    /// that follows a control code unit is written in hexadecimal as well,
    /// so the digit is not read as part of the escape before it.
    pub fn escape_c(&self) -> Self {
        let mut units: Vec<u16> = Vec::with_capacity(self.len());
        let mut hexadecimal = false;
        for &unit in self.as_utf16().iter() {
            if let Some(escape) = control_escape(unit) {
                units.extend(escape.encode_utf16());
                hexadecimal = false;
                continue;
            }
            if hexadecimal && is_hexadecimal_digit(unit) {
                push_hexadecimal(&mut units, unit);
                continue;
            }
            if unit < 0x20 {
                hexadecimal = true;
                push_hexadecimal(&mut units, unit);
                continue;
            }
            hexadecimal = false;
            units.push(unit);
        }
        Self::from_vec(units)
    }

    /// The text an escaped value stands for.
    ///
    /// The value is empty. Escape sequences are decoded while a string
    /// literal is scanned, and no value-level call decodes them.
    pub fn unescape_c(&self) -> Self {
        Self::new()
    }

    /// The number this text is read as.
    ///
    /// A script's arithmetic reads text that is not a number as the integer
    /// zero; this call keeps that failure distinct, so the one conversion
    /// that applies the rule is the one that decides it.
    ///
    /// # Errors
    ///
    /// [`NumberError::NotANumber`] when the text does not begin with a
    /// number.
    #[inline(always)]
    pub fn to_number(&self) -> Result<Number, NumberError> {
        let Some(text) = self.inner() else {
            return Err(NumberError::NotANumber);
        };
        match text.num_tag.get() {
            NUM_INTEGER => Ok(Number::Integer(text.num_bits.get() as i64)),
            NUM_REAL => Ok(Number::Real(f64::from_bits(text.num_bits.get()))),
            NUM_NOT_A_NUMBER => Err(NumberError::NotANumber),
            _ => Self::parse_and_cache_number(text),
        }
    }

    /// Parses `text` as a number and caches the result on the immutable record.
    #[inline(never)]
    fn parse_and_cache_number(text: &TjsText) -> Result<Number, NumberError> {
        match number::parse(text.units()) {
            Ok(parsed) => match parsed.number {
                Number::Integer(value) => {
                    text.num_bits.set(value as u64);
                    text.num_tag.set(NUM_INTEGER);
                    Ok(Number::Integer(value))
                }
                Number::Real(value) => {
                    text.num_bits.set(value.to_bits());
                    text.num_tag.set(NUM_REAL);
                    Ok(Number::Real(value))
                }
            },
            Err(NumberError::NotANumber) => {
                text.num_tag.set(NUM_NOT_A_NUMBER);
                Err(NumberError::NotANumber)
            }
            Err(error) => Err(error),
        }
    }

    /// The integer this text is read as, with a real truncated toward zero.
    ///
    /// # Errors
    ///
    /// [`NumberError::NotANumber`] when the text does not begin with a
    /// number, and [`NumberError::RealOutOfRange`] when it is a real that no
    /// 64-bit integer can hold.
    #[inline]
    pub fn to_integer(&self) -> Result<i64, NumberError> {
        self.to_number()?.to_integer()
    }

    /// The real this text is read as.
    ///
    /// # Errors
    ///
    /// [`NumberError::NotANumber`] when the text does not begin with a
    /// number.
    #[inline]
    pub fn to_real(&self) -> Result<f64, NumberError> {
        Ok(self.to_number()?.to_real())
    }
}

impl Default for TjsString {
    fn default() -> Self {
        Self::new()
    }
}

impl From<&str> for TjsString {
    fn from(text: &str) -> Self {
        // the first byte that is either not plain ASCII or the zero that
        // ends the text; everything before it is one code unit per byte, so
        // one scan decides between the two routes
        let bytes = text.as_bytes();
        let end = bytes
            .iter()
            .position(|&byte| byte == 0 || !byte.is_ascii())
            .unwrap_or(bytes.len());
        if end == bytes.len() || bytes[end] == 0 {
            if end <= INLINE_CAP {
                return Self::build_inline(end, |dst| {
                    for (slot, &byte) in dst.iter_mut().zip(&bytes[..end]) {
                        *slot = u16::from(byte);
                    }
                });
            }
            let mut units = Vec::with_capacity(end);
            units.extend(bytes[..end].iter().copied().map(u16::from));
            return Self::from_shared(units.into_boxed_slice());
        }
        // a character of four bytes is two code units and every other
        // character is no wider than the bytes it takes, so the byte length
        // bounds the code-unit count
        let text = match text[end..].find('\0') {
            Some(zero) => &text[..end + zero],
            None => text,
        };
        let mut units: Vec<u16> = Vec::with_capacity(text.len());
        units.extend(text.encode_utf16());
        Self::from_shared(units.into_boxed_slice())
    }
}

impl From<String> for TjsString {
    fn from(text: String) -> Self {
        Self::from(text.as_str())
    }
}

impl From<&[u16]> for TjsString {
    fn from(units: &[u16]) -> Self {
        Self::from_units(units)
    }
}

impl From<Vec<u16>> for TjsString {
    fn from(units: Vec<u16>) -> Self {
        Self::from_vec(units)
    }
}

impl From<&Number> for TjsString {
    fn from(number: &Number) -> Self {
        match number {
            Number::Integer(value) => Self::from_integer(*value),
            Number::Real(_) => Self::from(number.to_string()),
        }
    }
}

impl PartialEq for TjsString {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        match (&self.text, &other.text) {
            (Some(left), Some(right)) => {
                if Rc::ptr_eq(left, right) {
                    return true;
                }
                let left_units = left.units();
                let right_units = right.units();
                if left_units.len() != right_units.len() {
                    return false;
                }
                let left_hash = left.hash.get();
                let right_hash = right.hash.get();
                if left_hash != 0 && right_hash != 0 && left_hash != right_hash {
                    return false;
                }
                left_units == right_units
            }
            (None, None) => true,
            _ => false,
        }
    }
}

impl Eq for TjsString {}

impl crate::vm::runtime::hash::TableKey for TjsString {
    /// The member hash the table files this text under.
    fn table_hash(&self) -> u32 {
        self.member_hash()
    }
}

impl PartialOrd for TjsString {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TjsString {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_utf16().cmp(other.as_utf16())
    }
}

impl fmt::Display for TjsString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for unit in char::decode_utf16(self.as_utf16().iter().copied()) {
            match unit {
                Ok(character) => formatter.write_char(character)?,
                Err(_) => formatter.write_char('\u{fffd}')?,
            }
        }
        Ok(())
    }
}

impl fmt::Debug for TjsString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("\"")?;
        for unit in char::decode_utf16(self.as_utf16().iter().copied()) {
            match unit {
                Ok(character) => {
                    for escaped in character.escape_debug() {
                        write!(formatter, "{escaped}")?;
                    }
                }
                Err(error) => {
                    let unit = error.unpaired_surrogate();
                    write!(formatter, "\\u{{{unit:04x}}}")?;
                }
            }
        }
        formatter.write_str("\"")
    }
}

/// The member hash of a sequence of code units.
fn hash_units(units: &[u16]) -> u32 {
    if units.is_empty() {
        return 0;
    }
    let mut hash: u32 = 0;
    for &unit in units {
        hash = hash.wrapping_add(u32::from(unit));
        hash = hash.wrapping_add(hash.wrapping_shl(10));
        hash ^= hash >> 6;
    }
    hash = hash.wrapping_add(hash.wrapping_shl(3));
    hash ^= hash >> 11;
    hash = hash.wrapping_add(hash.wrapping_shl(15));
    if hash == 0 { u32::MAX } else { hash }
}

/// The escape a named control code unit is written as, if it has one.
fn control_escape(unit: u16) -> Option<&'static str> {
    match unit {
        0x07 => Some("\\a"),
        0x08 => Some("\\b"),
        0x0c => Some("\\f"),
        0x0a => Some("\\n"),
        0x0d => Some("\\r"),
        0x09 => Some("\\t"),
        0x0b => Some("\\v"),
        0x5c => Some("\\\\"),
        0x27 => Some("\\'"),
        0x22 => Some("\\\""),
        _ => None,
    }
}

/// Whether the code unit is a hexadecimal digit.
fn is_hexadecimal_digit(unit: u16) -> bool {
    matches!(unit, 0x30..=0x39 | 0x41..=0x46 | 0x61..=0x66)
}

/// Write a code unit as a two-digit hexadecimal escape.
fn push_hexadecimal(units: &mut Vec<u16>, unit: u16) {
    const DIGITS: [u8; 16] = *b"0123456789abcdef";
    units.push(u16::from(b'\\'));
    units.push(u16::from(b'x'));
    units.push(u16::from(DIGITS[usize::from((unit >> 4) & 0x0f)]));
    units.push(u16::from(DIGITS[usize::from(unit & 0x0f)]));
}

#[cfg(test)]
mod tests {
    use super::TjsString;
    use crate::vm::runtime::number::{self, Number, NumberError};

    // reference/cpp/core/tjs2/tjsVariantString.cpp:500-504
    #[test]
    fn the_length_counts_code_units() {
        let outside_the_basic_plane = TjsString::from("\u{29e3d}");
        assert_eq!(outside_the_basic_plane.len(), 2);
        assert_eq!(outside_the_basic_plane.as_utf16(), &[0xd867, 0xde3d]);
        let lone_surrogate = TjsString::from(vec![0xd800u16]);
        assert_eq!(lone_surrogate.len(), 1);
        assert_eq!(lone_surrogate.as_utf16(), &[0xd800]);
        assert!(TjsString::new().is_empty());
        assert_eq!(TjsString::from("abc").as_utf16(), &[0x61, 0x62, 0x63]);
    }

    // reference/cpp/core/tjs2/tjsVariantString.cpp:507-516
    // reference/cpp/core/tjs2/tjsLex.cpp:290-306
    #[test]
    fn a_zero_code_unit_ends_the_text() {
        let text = TjsString::from(vec![0x61u16, 0x00, 0x62]);
        assert_eq!(text.len(), 1);
        assert_eq!(text, TjsString::from("a"));
        assert!(TjsString::from("\0").is_empty());
        assert!(TjsString::from(vec![0u16]).is_empty());
    }

    // reference/cpp/core/tjs2/tjsConfig.cpp:551-566
    // reference/cpp/core/tjs2/tjsString.h:167-176
    // reference/cpp/core/tjs2/tjsString.h:211-217
    #[test]
    fn the_comparison_is_by_code_unit() {
        assert_eq!(
            TjsString::from("abc"),
            TjsString::from(vec![0x61u16, 0x62, 0x63])
        );
        assert!(TjsString::from("abc") < TjsString::from("abd"));
        assert!(TjsString::from("ab") < TjsString::from("abc"));
        // the case is not folded: `A` is 0x41 and `a` is 0x61
        assert!(TjsString::from("A") < TjsString::from("a"));
        assert_ne!(TjsString::from("ABC"), TjsString::from("abc"));
        // a code unit decides, not a code point: the pair of a character
        // outside the basic plane starts below 0xffff
        assert!(TjsString::from("\u{29e3d}") < TjsString::from("\u{ffff}"));
    }

    // reference/cpp/core/tjs2/tjsHashSearch.h:57-78
    #[test]
    fn the_member_hash_is_the_routines_value() {
        assert_eq!(TjsString::new().member_hash(), 0);
        assert_eq!(TjsString::from("a").member_hash(), 3_392_050_242);
        assert_eq!(TjsString::from("abc").member_hash(), 3_977_453_403);
        assert_eq!(TjsString::from("length").member_hash(), 2_508_072_249);
    }

    // reference/cpp/core/tjs2/tjsVariantString.cpp:500-516
    #[test]
    fn a_utf8_constant_compares_with_the_same_units() {
        let outside_the_basic_plane = TjsString::from("\u{29e3d}");
        assert!(outside_the_basic_plane.eq_str("\u{29e3d}"));
        assert!(!outside_the_basic_plane.eq_str("\u{29e3e}"));
        assert!(!outside_the_basic_plane.eq_str(""));
        assert!(TjsString::new().eq_str(""));
        assert!(!TjsString::new().eq_str("a"));
        assert!(TjsString::from("length").eq_str("length"));
        assert!(!TjsString::from("length").eq_str("lengths"));
    }

    // reference/cpp/core/tjs2/tjsHashSearch.h:57-78
    #[test]
    fn the_hash_and_the_units_agree() {
        let from_text = TjsString::from("\u{29e3d}");
        let from_units = TjsString::from(vec![0xd867u16, 0xde3d]);
        assert_eq!(from_text, from_units);
        assert_eq!(from_text.member_hash(), from_units.member_hash());
        assert_ne!(from_text.member_hash(), TjsString::new().member_hash());
    }

    // reference/krkr2/cpp/core/tjs2/tjsVariant.cpp:213-216
    #[test]
    fn an_integer_writes_its_decimal_units() {
        for value in [0, 1, -1, 12, -12, i64::MAX, i64::MIN] {
            assert_eq!(
                TjsString::from(&Number::Integer(value)),
                TjsString::from(value.to_string())
            );
        }
    }

    // reference/cpp/core/tjs2/tjsHashSearch.h:57-78
    // reference/cpp/core/tjs2/tjsHashSearch.h:243
    #[test]
    fn the_table_key_is_the_member_hash() {
        use crate::vm::runtime::hash::TableKey;

        let pinned = [
            (TjsString::new(), 0u32),
            (TjsString::from("a"), 3_392_050_242),
            (TjsString::from("abc"), 3_977_453_403),
            (TjsString::from("length"), 2_508_072_249),
        ];
        for (value, member_hash) in pinned {
            assert_eq!(TableKey::table_hash(&value), member_hash);
            assert_eq!(TableKey::table_hash(&value), value.member_hash());
        }
    }

    // reference/cpp/core/tjs2/tjsString.h:262-273
    #[test]
    fn concatenation_appends_the_units() {
        // 21 code units is the longest text the shipped string keeps
        // inline, and a longer one is a buffer; this value has one
        // representation at every length, so the boundary changes nothing
        let ten = TjsString::from("0123456789");
        let twenty = ten.concat(&ten);
        assert_eq!(twenty.len(), 20);
        let twenty_one = twenty.concat(&TjsString::from("0"));
        assert_eq!(twenty_one, TjsString::from("012345678901234567890"));
        assert_eq!(twenty_one.len(), 21);
        let twenty_two = twenty_one.concat(&TjsString::from("1"));
        assert_eq!(twenty_two, TjsString::from("0123456789012345678901"));
        assert_eq!(twenty_two.len(), 22);
        assert_eq!(TjsString::new().concat(&TjsString::new()), TjsString::new());
        assert_eq!(TjsString::new().concat(&ten), ten);
        assert_eq!(ten.concat(&TjsString::new()), ten);
    }

    // reference/cpp/core/tjs2/tjsString.cpp:160-230
    #[test]
    fn escaping_writes_the_named_escapes() {
        let controls = TjsString::from(vec![0x07u16, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d]);
        assert_eq!(
            controls.escape_c(),
            TjsString::from("\\a\\b\\t\\n\\v\\f\\r")
        );
        assert_eq!(TjsString::from("\\").escape_c(), TjsString::from("\\\\"));
        assert_eq!(TjsString::from("'").escape_c(), TjsString::from("\\'"));
        assert_eq!(TjsString::from("\"").escape_c(), TjsString::from("\\\""));
        assert_eq!(
            TjsString::from("\u{01}").escape_c(),
            TjsString::from("\\x01")
        );
        // a hexadecimal digit after a control unit is written as an escape
        assert_eq!(
            TjsString::from("\u{01}a").escape_c(),
            TjsString::from("\\x01\\x61")
        );
        assert_eq!(
            TjsString::from("\u{01}z").escape_c(),
            TjsString::from("\\x01z")
        );
        assert_eq!(
            TjsString::from("\u{01}\u{02}").escape_c(),
            TjsString::from("\\x01\\x02")
        );
        assert_eq!(
            TjsString::from("plain text").escape_c(),
            TjsString::from("plain text")
        );
        // a lone surrogate is a code unit like any other
        assert_eq!(
            TjsString::from(vec![0xd800u16]).escape_c().as_utf16(),
            &[0xd800]
        );
    }

    // reference/cpp/core/tjs2/tjsString.cpp:232-235
    #[test]
    fn unescaping_answers_an_empty_value() {
        assert!(TjsString::from("\\n").unescape_c().is_empty());
        assert!(TjsString::from("abc").unescape_c().is_empty());
        assert!(TjsString::new().unescape_c().is_empty());
    }

    // reference/cpp/core/tjs2/tjsVariantString.cpp:481-493
    // reference/cpp/core/tjs2/tjsVariantString.cpp:457-478
    // reference/cpp/core/tjs2/tjsLex.cpp:700-727
    #[test]
    fn the_arithmetic_coercion_reads_the_number() {
        assert_eq!(
            TjsString::from("12abc").to_number(),
            Ok(Number::Integer(12))
        );
        assert_eq!(TjsString::from("0x1f").to_number(), Ok(Number::Integer(31)));
        assert_eq!(TjsString::from("12.5").to_number(), Ok(Number::Real(12.5)));
        assert_eq!(TjsString::from("12.5").to_integer(), Ok(12));
        assert_eq!(TjsString::from("12").to_real(), Ok(12.0));
        // a text that is not a number is its own outcome, not a zero
        assert_eq!(
            TjsString::from(" 12 ").to_number(),
            Err(NumberError::NotANumber)
        );
        assert_eq!(
            TjsString::from("").to_integer(),
            Err(NumberError::NotANumber)
        );
        // the one number entry is the one the coercion reads
        assert_eq!(
            TjsString::from("1e3").to_number(),
            number::parse(&[0x31u16, 0x65, 0x33]).map(|parsed| parsed.number)
        );
    }

    // reference/cpp/core/tjs2/tjsVariant.cpp:213-249
    // reference/cpp/core/tjs2/tjsVariant.h:755-771
    #[test]
    fn a_number_is_written_as_text() {
        assert_eq!(TjsString::from(&Number::Integer(12)), TjsString::from("12"));
        assert_eq!(
            TjsString::from(&Number::Integer(i64::MIN)),
            TjsString::from("-9223372036854775808")
        );
        assert_eq!(TjsString::from(&Number::Real(0.5)), TjsString::from("0.5"));
        assert_eq!(
            TjsString::from(&Number::Real(-0.0)),
            TjsString::from("-0.0")
        );
        assert_eq!(
            TjsString::from(&Number::Real(f64::NAN)),
            TjsString::from("NaN")
        );
    }

    // reference/cpp/core/tjs2/tjsVariantString.h:72-81
    #[test]
    fn the_display_form_substitutes_a_lone_surrogate() {
        let text = TjsString::from(vec![0x61u16, 0xd800, 0x62]);
        assert_eq!(text.to_string(), "a\u{fffd}b");
        assert_eq!(format!("{text:?}"), "\"a\\u{d800}b\"");
        assert_eq!(text.as_utf16(), &[0x61, 0xd800, 0x62]);
    }
}
