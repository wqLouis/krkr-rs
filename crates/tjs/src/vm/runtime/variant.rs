//! The variant: the value a script holds, and the language's operators.
//!
//! A value is one of six kinds: the empty variant (`void`), an integer, a
//! real, a text, an octet, or an object. The empty variant is the one an
//! unset member reads as; `null` is an *object* whose handle is absent, not
//! the empty variant, so the two are different values.
//!
//! A value is immutable: an operator answers a new value, and never changes its
//! operands. The one write an operator takes is the place its caller names for
//! the answer. Every conversion and every operator names the rule it follows,
//! and a conversion the language does not define is a typed error — the
//! language raises there, and so does this module.
//!
//! # The one deliberate divergence
//!
//! A quotient that does not fit a 64-bit integer is a typed error here, where
//! the shipped engine divides into the hardware's trap: `i64::MIN / -1` and
//! `-i64::MIN` stop the process there. A script sees a raised error instead of
//! losing the process, and the error names the range it could not hold. Every
//! other rule is the language's, and the tests state it above their assertions.

use std::cmp::Ordering;
use std::fmt;
use std::rc::Rc;

use super::number::{Number, NumberError};
use super::object::Dispatch;
use super::octet::Octet;
use super::string::TjsString;

/// An object value: the object, and the receiver its members are called on.
///
/// Both handles are shared, so cloning an object value never copies the
/// object. An absent object is the language's `null`.
#[derive(Clone, Default)]
pub struct Closure(Option<Rc<Handles>>);

/// The handles an object value carries, in the form that holds them.
///
/// Each form names the handles the value carries; only [`Handles::Pair`]
/// carries two of them, and the form is shared, so a copy of a value is a copy
/// of one handle and an absent form is the null object.
#[derive(Clone)]
enum Handles {
    /// The object, with no receiver of its own.
    Object(Rc<dyn Dispatch>),
    /// A receiver, and no object.
    Receiver(Rc<dyn Dispatch>),
    /// The object, and itself as its receiver.
    Bound(Rc<dyn Dispatch>),
    /// The object, and another object as its receiver.
    Pair(Pair),
}

/// An object, and a receiver that is another object.
#[derive(Clone)]
struct Pair {
    /// The object.
    object: Rc<dyn Dispatch>,
    /// The receiver.
    objthis: Rc<dyn Dispatch>,
}

impl Closure {
    /// The null object.
    pub fn null() -> Self {
        Self::default()
    }

    /// A value of one object, with no receiver of its own.
    pub fn new(object: Rc<dyn Dispatch>) -> Self {
        Self::of(Handles::Object(object))
    }

    /// A value of one object that is its own receiver.
    ///
    /// A view over a retained closure keeps the binding the closure carried:
    /// a distinct receiver stays attached, and a function with no receiver of
    /// its own stays unbound so a call reaches it with the caller's receiver.
    pub fn bound(object: Rc<dyn Dispatch>) -> Self {
        if let Some(receiver) = object.closure_receiver()
            && !Rc::ptr_eq(&object, &receiver)
        {
            return Self::with(Some(object), Some(receiver));
        }
        if object.closure_unbound() {
            return Self::new(object);
        }
        Self::of(Handles::Bound(object))
    }

    /// A value of the two handles.
    pub fn with(object: Option<Rc<dyn Dispatch>>, objthis: Option<Rc<dyn Dispatch>>) -> Self {
        match (object, objthis) {
            (None, None) => Self::null(),
            (Some(object), None) => Self::new(object),
            (None, Some(objthis)) => Self::of(Handles::Receiver(objthis)),
            (Some(object), Some(objthis)) => {
                if Rc::ptr_eq(&object, &objthis) {
                    Self::bound(object)
                } else {
                    Self::of(Handles::Pair(Pair { object, objthis }))
                }
            }
        }
    }

    /// The value of the form, in its shared handle.
    fn of(handles: Handles) -> Self {
        Self(Some(Rc::new(handles)))
    }

    /// Whether the value is the null object.
    pub fn is_null(&self) -> bool {
        self.object().is_none()
    }

    /// The object handle; `None` is `null`.
    pub fn object(&self) -> Option<&Rc<dyn Dispatch>> {
        self.0.as_deref().and_then(Handles::object)
    }

    /// The receiver, when it differs from the object.
    pub fn objthis(&self) -> Option<&Rc<dyn Dispatch>> {
        self.0.as_deref().and_then(Handles::objthis)
    }

    /// The same object, with `objthis` as its receiver.
    pub fn rebind(&self, objthis: Option<Rc<dyn Dispatch>>) -> Self {
        Self::with(self.object().cloned(), objthis)
    }

    /// Whether the two values carry one object handle.
    pub fn same_object(&self, other: &Self) -> bool {
        same_handle(self.object(), other.object())
    }

    /// Whether the two values carry one object and one receiver.
    pub fn same(&self, other: &Self) -> bool {
        self.same_object(other) && same_handle(self.objthis(), other.objthis())
    }

    /// The object form: the two handles and the first class name of each.
    fn form(&self) -> TjsString {
        let object = handle_form(self.object());
        let objthis = handle_form(self.objthis());
        TjsString::from(format!("(object {object}:{objthis})"))
    }
}

/// One handle's address and class name in an object's text form.
fn handle_form(handle: Option<&Rc<dyn Dispatch>>) -> String {
    let Some(handle) = handle else {
        return String::from("0x0");
    };
    // the data address, not the fat pointer: its metadata half is Rust's, and
    // the object's form is one address per handle
    let mut form = format!("{:p}", Rc::as_ptr(handle) as *const ());
    if let Some(kind) = handle.text_type() {
        form.push('[');
        form.push_str(&kind.to_string());
        form.push(']');
    }
    form
}

impl Handles {
    /// The object handle, when the value carries one.
    fn object(&self) -> Option<&Rc<dyn Dispatch>> {
        match self {
            Self::Receiver(_) => None,
            Self::Object(object) | Self::Bound(object) => Some(object),
            Self::Pair(pair) => Some(&pair.object),
        }
    }

    /// The receiver handle, when the value carries one.
    fn objthis(&self) -> Option<&Rc<dyn Dispatch>> {
        match self {
            Self::Object(_) => None,
            Self::Receiver(objthis) | Self::Bound(objthis) => Some(objthis),
            Self::Pair(pair) => Some(&pair.objthis),
        }
    }
}

/// Whether two object handles name the same object; two absent handles match.
fn same_handle(left: Option<&Rc<dyn Dispatch>>, right: Option<&Rc<dyn Dispatch>>) -> bool {
    let (Some(left), Some(right)) = (left, right) else {
        return left.is_none() && right.is_none();
    };
    if Rc::ptr_eq(left, right) {
        return true;
    }
    // one object can be named by more than one handle -- a native call hands
    // its receiver over as a second one -- so identity is the object's own id,
    // which a runtime never reuses, and not the address of the handle it arrived in
    match (left.object_id(), right.object_id()) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

impl fmt::Debug for Closure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "Closure {{ object: {}, objthis: {} }}",
            self.object().is_some(),
            self.objthis().is_some()
        )
    }
}

/// A script value: one of the six kinds the language has.
#[derive(Default)]
pub enum Variant {
    /// The empty variant.
    #[default]
    Void,
    /// A 64-bit signed integer.
    Integer(i64),
    /// A 64-bit real.
    Real(f64),
    /// A text.
    String(TjsString),
    /// A byte value.
    Octet(Octet),
    /// An object value.
    Object(Closure),
}

/// A value copies what holds no handle and shares what holds one: a copy of a
/// text, of an octet and of an object is the increment of the handle it carries,
/// and a copy of the empty variant, of an integer and of a real is the value.
impl Clone for Variant {
    #[inline(always)]
    fn clone(&self) -> Self {
        match self {
            Self::Void => Self::Void,
            Self::Integer(value) => Self::Integer(*value),
            Self::Real(value) => Self::Real(*value),
            Self::String(_) | Self::Octet(_) | Self::Object(_) => self.clone_shared(),
        }
    }
}

impl Variant {
    /// Releases what the value holds.
    ///
    /// The empty variant, an integer and a real hold nothing, so releasing one
    /// is the tag it reads and nothing is released. A text, an octet and an
    /// object release the handle they carry, which is the one part that is not
    /// the value's own words and stays out of line.
    #[inline(always)]
    pub fn clear(mut self) {
        self.replace(Self::Void);
        std::mem::forget(self);
    }

    /// Writes an integer into this slot, updating the payload in place when the
    /// slot already holds an integer.
    #[inline(always)]
    pub(crate) fn store_integer(&mut self, value: i64) {
        if let Self::Integer(slot) = self {
            *slot = value;
        } else {
            self.replace(Self::Integer(value));
        }
    }

    /// Writes a real into this slot, updating the payload in place when the
    /// slot already holds a real.
    #[inline(always)]
    pub(crate) fn store_real(&mut self, value: f64) {
        if let Self::Real(slot) = self {
            *slot = value;
        } else {
            self.replace(Self::Real(value));
        }
    }

    /// Writes the new value into this one, releasing the value it held.
    ///
    /// The value it held is released exactly once, and the value it takes is
    /// never released here: this is what a register write is. The tag is read
    /// where the value lies, so only a value that holds a handle is moved out;
    /// a place that holds none is overwritten and the value it held is
    /// forgotten. The new value is in place before the value it displaced is
    /// released.
    #[inline(always)]
    pub fn replace(&mut self, value: Self) {
        match self {
            Self::Void | Self::Integer(_) | Self::Real(_) => {
                std::mem::forget(std::mem::replace(self, value));
            }
            Self::String(_) | Self::Octet(_) | Self::Object(_) => {
                let old = std::mem::replace(self, value);
                Self::release_held(old);
            }
        }
    }

    /// Releases the value a place held when it was overwritten.
    ///
    /// Called only for a value whose kind holds a handle.
    #[cold]
    #[inline(never)]
    fn release_held(old: Self) {
        drop(old);
    }

    /// The clone of a value that holds a shared handle: a text, an octet or an
    /// object.
    ///
    /// A copy of one of those is the increment of the handle it carries, which
    /// is the one part of a clone that is not the copy of the value's own words.
    #[cold]
    #[inline(never)]
    fn clone_shared(&self) -> Self {
        match self {
            Self::String(text) => Self::String(text.clone()),
            Self::Octet(octet) => Self::Octet(octet.clone()),
            Self::Object(closure) => Self::Object(closure.clone()),
            // the kinds that hold no handle are copied by `clone`; these arms
            // answer the same copy
            Self::Void => Self::Void,
            Self::Integer(value) => Self::Integer(*value),
            Self::Real(value) => Self::Real(*value),
        }
    }
}

impl From<i64> for Variant {
    fn from(value: i64) -> Self {
        Self::Integer(value)
    }
}

impl From<f64> for Variant {
    fn from(value: f64) -> Self {
        Self::Real(value)
    }
}

impl From<&str> for Variant {
    fn from(text: &str) -> Self {
        Self::String(TjsString::from(text))
    }
}

impl From<TjsString> for Variant {
    fn from(text: TjsString) -> Self {
        Self::String(text)
    }
}

impl From<Octet> for Variant {
    fn from(octet: Octet) -> Self {
        Self::Octet(octet)
    }
}

impl From<Closure> for Variant {
    fn from(closure: Closure) -> Self {
        Self::Object(closure)
    }
}

impl From<Number> for Variant {
    #[inline(always)]
    fn from(number: Number) -> Self {
        match number {
            Number::Integer(value) => Self::Integer(value),
            Number::Real(value) => Self::Real(value),
        }
    }
}

impl fmt::Debug for Variant {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Void => formatter.write_str("Void"),
            Self::Integer(value) => write!(formatter, "Integer({value})"),
            Self::Real(value) => write!(formatter, "Real({value})"),
            Self::String(text) => write!(formatter, "String({text:?})"),
            Self::Octet(octet) => write!(formatter, "{octet:?}"),
            Self::Object(closure) => write!(formatter, "Object({closure:?})"),
        }
    }
}

impl Variant {
    /// The kind, in the spelling the `typeof` operator answers with.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Void => "void",
            Self::Integer(_) => "Integer",
            Self::Real(_) => "Real",
            Self::String(_) => "String",
            Self::Octet(_) => "Octet",
            Self::Object(_) => "Object",
        }
    }

    /// The value in the engine's readable form, as a message quotes it.
    ///
    /// The kind is written in parentheses and the value after it, and an
    /// object is written as its form. The text is cut to 512 code units; a cut
    /// text ends in `...`.
    pub fn readable(&self) -> TjsString {
        let form = match self {
            Self::Void => TjsString::from("()"),
            Self::Integer(value) => TjsString::from(format!("(int){value}")),
            Self::Real(value) => TjsString::from(format!("(real){}", Number::Real(*value))),
            Self::String(text) => {
                let mut form: Vec<u16> = "(string)\"".encode_utf16().collect();
                form.extend_from_slice(text.escape_c().as_utf16());
                form.push(u16::from(b'"'));
                TjsString::from(form)
            }
            Self::Octet(octet) => TjsString::from(format!("(octet)<% {octet} %>")),
            Self::Object(closure) => TjsString::from(format!("(object){}", closure.form())),
        };
        trim_readable(form)
    }

    /// The failure of a conversion this value refuses: the kind it was asked
    /// for, and this value in the readable form a message quotes.
    ///
    /// The value the conversion was asked of is the one a message names, so
    /// the failure carries it and no caller has to work out which operand it
    /// was.
    fn refused(&self, target: Target) -> VariantError {
        VariantError::Convert {
            to: target.name(),
            value: self.readable(),
        }
    }

    /// The value as a text.
    ///
    /// The empty variant is the empty text, a number is its text, a text is
    /// itself, and an object is its form — the two handles it carries, and
    /// `0x0` for a handle it does not. An octet has no text.
    pub fn to_string(&self) -> Result<TjsString, VariantError> {
        match self {
            Self::Void => Ok(TjsString::new()),
            Self::Integer(value) => Ok(TjsString::from(&Number::Integer(*value))),
            Self::Real(value) => Ok(TjsString::from(&Number::Real(*value))),
            Self::String(text) => Ok(text.clone()),
            Self::Octet(_) => Err(self.refused(Target::Text)),
            Self::Object(closure) => Ok(closure.form()),
        }
    }

    /// The value as a number.
    ///
    /// The empty variant is the integer zero. A text is read with the
    /// language's rules, and a text that is not a number is the *integer*
    /// zero, not an error: that is the one rule a text's own conversion does
    /// not own. An object and an octet are not numbers.
    pub fn to_number(&self) -> Result<Number, VariantError> {
        match self {
            Self::Void => Ok(Number::Integer(0)),
            Self::Integer(value) => Ok(Number::Integer(*value)),
            Self::Real(value) => Ok(Number::Real(*value)),
            Self::String(text) => match text.to_number() {
                Ok(number) => Ok(number),
                Err(NumberError::NotANumber) => Ok(Number::Integer(0)),
                Err(NumberError::RealOutOfRange) => Err(self.refused(Target::Number)),
            },
            Self::Octet(_) | Self::Object(_) => Err(self.refused(Target::Number)),
        }
    }

    /// The value as an integer, with a real truncated toward zero.
    ///
    /// A real outside the inclusive lower and exclusive upper integer bounds,
    /// including an infinity or not-a-number, converts to [`i64::MIN`]. The
    /// upper bound is exclusive because the greatest integer rounds up to
    /// `2^63` when represented as a real.
    #[inline(always)]
    pub fn to_integer(&self) -> Result<i64, VariantError> {
        match self {
            Self::Integer(value) => Ok(*value),
            Self::Void => Ok(0),
            Self::Real(value) => Ok(integer_of_real(*value)),
            Self::String(text) => match text.to_number() {
                Ok(number) => Ok(integer_of(number)),
                Err(NumberError::NotANumber) => Ok(0),
                Err(NumberError::RealOutOfRange) => Err(self.refused(Target::Integer)),
            },
            Self::Octet(_) | Self::Object(_) => Err(self.refused(Target::Integer)),
        }
    }

    /// The value as a real.
    #[inline(always)]
    pub fn to_real(&self) -> Result<f64, VariantError> {
        match self {
            Self::Real(value) => Ok(*value),
            Self::Integer(value) => Ok(*value as f64),
            Self::Void => Ok(0.0),
            Self::String(text) => match text.to_number() {
                Ok(number) => Ok(number.to_real()),
                Err(NumberError::NotANumber) => Ok(0.0),
                Err(NumberError::RealOutOfRange) => Err(self.refused(Target::Real)),
            },
            Self::Octet(_) | Self::Object(_) => Err(self.refused(Target::Real)),
        }
    }

    /// The value as an octet.
    ///
    /// The empty variant is the empty octet, an octet is itself, and every
    /// other kind has no octet.
    pub fn to_octet(&self) -> Result<Octet, VariantError> {
        match self {
            Self::Void => Ok(Octet::new()),
            Self::Octet(octet) => Ok(octet.clone()),
            Self::Integer(_) | Self::Real(_) | Self::String(_) | Self::Object(_) => {
                Err(self.refused(Target::Octet))
            }
        }
    }

    /// The value when it is a number, without converting another kind.
    #[inline(always)]
    fn number(&self) -> Option<Number> {
        match self {
            Self::Integer(value) => Some(Number::Integer(*value)),
            Self::Real(value) => Some(Number::Real(*value)),
            Self::Void | Self::String(_) | Self::Octet(_) | Self::Object(_) => None,
        }
    }

    /// The integer a value reads as, taking an integer directly.
    #[inline(always)]
    fn integer_or_convert(&self) -> Result<i64, VariantError> {
        match self {
            Self::Integer(value) => Ok(*value),
            _ => self.to_integer(),
        }
    }

    /// The value of `self + other` when both operands are numbers, written into
    /// `out`.
    ///
    /// Two integers add as integers, so a sum that does not fit wraps, and every
    /// other numeric pair adds as a real. It answers `false`, and leaves `out`
    /// untouched, for a pair [`Variant::add`] answers: a text concatenates, two
    /// octets concatenate their bytes, and the empty variant beside a number
    /// keeps the other operand's kind.
    ///
    /// `out` must not be either operand: the result is written after both are
    /// read, and a caller whose destination is an operand reads that operand
    /// into a place of its own first.
    #[inline(always)]
    pub fn add_numbers(&self, other: &Self, out: &mut Self) -> bool {
        match (self, other) {
            (Self::Integer(left), Self::Integer(right)) => {
                out.store_integer(left.wrapping_add(*right));
                true
            }
            (Self::Real(left), Self::Real(right)) => {
                out.store_real(left + right);
                true
            }
            (Self::Integer(left), Self::Real(right)) => {
                out.store_real(*left as f64 + right);
                true
            }
            (Self::Real(left), Self::Integer(right)) => {
                out.store_real(left + *right as f64);
                true
            }
            _ => false,
        }
    }

    /// The value of `self + other`, written into `out`.
    ///
    /// The two operands are read before the answer is written, so `out` must
    /// not be either of them.
    #[inline(always)]
    pub(crate) fn add_into(&self, other: &Self, out: &mut Self) -> Result<(), VariantError> {
        if self.add_numbers(other, out) {
            return Ok(());
        }
        add_other(self, other, out)
    }

    /// The value of `self + other`.
    ///
    /// A text operand concatenates instead of converting: the other operand's
    /// text follows this one's. Two octets concatenate their bytes, two
    /// integers add, and an empty variant beside a number keeps the number's
    /// kind. Everything else adds as a real.
    pub fn add(&self, other: &Self) -> Result<Self, VariantError> {
        let mut answer = Self::Void;
        self.add_into(other, &mut answer)?;
        Ok(answer)
    }

    /// The value of `self - other`, written into `out`.
    ///
    /// Two integers subtract as integers and every other pair subtracts as a
    /// real. `out` must not be either operand.
    #[inline(always)]
    pub(crate) fn subtract_into(&self, other: &Self, out: &mut Self) -> Result<(), VariantError> {
        match (self, other) {
            (Self::Integer(left), Self::Integer(right)) => {
                out.store_integer(left.wrapping_sub(*right));
                Ok(())
            }
            (Self::Real(left), Self::Real(right)) => {
                out.store_real(left - right);
                Ok(())
            }
            (Self::Integer(left), Self::Real(right)) => {
                out.store_real(*left as f64 - right);
                Ok(())
            }
            (Self::Real(left), Self::Integer(right)) => {
                out.store_real(left - *right as f64);
                Ok(())
            }
            _ => subtract_other(self, other, out),
        }
    }

    /// The value of `self - other`: two integers subtract, every other pair
    /// subtracts as a real.
    pub fn subtract(&self, other: &Self) -> Result<Self, VariantError> {
        let mut answer = Self::Void;
        self.subtract_into(other, &mut answer)?;
        Ok(answer)
    }

    /// The value of `self * other`, written into `out`.
    ///
    /// Two integers multiply as integers and every other pair multiplies as a
    /// real. `out` must not be either operand.
    #[inline(always)]
    pub(crate) fn multiply_into(&self, other: &Self, out: &mut Self) -> Result<(), VariantError> {
        match (self, other) {
            (Self::Integer(left), Self::Integer(right)) => {
                out.store_integer(left.wrapping_mul(*right));
                Ok(())
            }
            (Self::Real(left), Self::Real(right)) => {
                out.store_real(left * right);
                Ok(())
            }
            (Self::Integer(left), Self::Real(right)) => {
                out.store_real(*left as f64 * right);
                Ok(())
            }
            (Self::Real(left), Self::Integer(right)) => {
                out.store_real(left * *right as f64);
                Ok(())
            }
            _ => multiply_other(self, other, out),
        }
    }

    /// The value of `self * other`: two integers multiply, every other pair
    /// multiplies as a real.
    pub fn multiply(&self, other: &Self) -> Result<Self, VariantError> {
        let mut answer = Self::Void;
        self.multiply_into(other, &mut answer)?;
        Ok(answer)
    }

    /// The value of `self / other`, written into `out`.
    ///
    /// A quotient is a real division, so a divisor of zero is an infinity or a
    /// not-a-number rather than an error. `out` must not be either operand.
    #[inline(always)]
    pub(crate) fn divide_into(&self, other: &Self, out: &mut Self) -> Result<(), VariantError> {
        if let (Some(left), Some(right)) = (self.number(), other.number()) {
            out.replace(Self::from(left.divide(right)));
            return Ok(());
        }
        divide_other(self, other, out)
    }

    /// The value of `self / other`: a real division, so a divisor of zero is
    /// an infinity or a not-a-number rather than an error.
    pub fn divide(&self, other: &Self) -> Result<Self, VariantError> {
        let mut answer = Self::Void;
        self.divide_into(other, &mut answer)?;
        Ok(answer)
    }

    /// The value of `self \ other`, written into `out`.
    ///
    /// Integer division converts the divisor before the dividend. `out` must
    /// not be either operand.
    #[inline(always)]
    pub(crate) fn idivide_into(&self, other: &Self, out: &mut Self) -> Result<(), VariantError> {
        let divisor = other.integer_or_convert()?;
        let dividend = self.integer_or_convert()?;
        out.replace(Self::idivide_integers(dividend, divisor)?);
        Ok(())
    }

    /// The value of `self \ other`: an integer division, whose divisor of
    /// zero raises.
    pub fn idivide(&self, other: &Self) -> Result<Self, VariantError> {
        let mut answer = Self::Void;
        self.idivide_into(other, &mut answer)?;
        Ok(answer)
    }

    /// The quotient of two integers, whose divisor of zero raises.
    #[inline(always)]
    pub(crate) fn idivide_integers(left: i64, right: i64) -> Result<Self, VariantError> {
        if right == 0 {
            return Err(VariantError::DivideByZero);
        }
        match left.checked_div(right) {
            Some(quotient) => Ok(Self::Integer(quotient)),
            None => Err(VariantError::IntegerOutOfRange),
        }
    }

    /// The value of `self % other`, written into `out`.
    ///
    /// A remainder converts the divisor first and rejects a zero divisor before
    /// converting the dividend. `out` must not be either operand.
    #[inline(always)]
    pub(crate) fn remainder_into(&self, other: &Self, out: &mut Self) -> Result<(), VariantError> {
        if let (Self::Integer(dividend), Self::Integer(divisor)) = (self, other) {
            if *divisor == 0 {
                return Err(VariantError::DivideByZero);
            }
            if *dividend == i64::MIN && *divisor == -1 {
                return Err(VariantError::IntegerOutOfRange);
            }
            out.store_integer(dividend % divisor);
            return Ok(());
        }
        let divisor = other.integer_or_convert()?;
        if divisor == 0 {
            return Err(VariantError::DivideByZero);
        }
        let dividend = self.integer_or_convert()?;
        out.replace(Self::remainder_integers(dividend, divisor)?);
        Ok(())
    }

    /// The value of `self % other`: the truncating remainder of two integers,
    /// whose divisor of zero raises.
    pub fn remainder(&self, other: &Self) -> Result<Self, VariantError> {
        let mut answer = Self::Void;
        self.remainder_into(other, &mut answer)?;
        Ok(answer)
    }

    /// The remainder of two integers with a non-zero divisor.
    #[inline(always)]
    pub(crate) fn remainder_integers(left: i64, right: i64) -> Result<Self, VariantError> {
        match left.checked_rem(right) {
            Some(remainder) => Ok(Self::Integer(remainder)),
            None => Err(VariantError::IntegerOutOfRange),
        }
    }

    /// The value of `self & other`, written into `out`.
    #[inline(always)]
    pub(crate) fn bit_and_into(&self, other: &Self, out: &mut Self) -> Result<(), VariantError> {
        out.replace(Self::Integer(
            self.integer_or_convert()? & other.integer_or_convert()?,
        ));
        Ok(())
    }

    /// The value of `self & other`, on the two integers.
    pub fn bit_and(&self, other: &Self) -> Result<Self, VariantError> {
        let mut answer = Self::Void;
        self.bit_and_into(other, &mut answer)?;
        Ok(answer)
    }

    /// The value of `self | other`, written into `out`.
    #[inline(always)]
    pub(crate) fn bit_or_into(&self, other: &Self, out: &mut Self) -> Result<(), VariantError> {
        out.replace(Self::Integer(
            self.integer_or_convert()? | other.integer_or_convert()?,
        ));
        Ok(())
    }

    /// The value of `self | other`, on the two integers.
    pub fn bit_or(&self, other: &Self) -> Result<Self, VariantError> {
        let mut answer = Self::Void;
        self.bit_or_into(other, &mut answer)?;
        Ok(answer)
    }

    /// The value of `self ^ other`, written into `out`.
    #[inline(always)]
    pub(crate) fn bit_xor_into(&self, other: &Self, out: &mut Self) -> Result<(), VariantError> {
        out.replace(Self::Integer(
            self.integer_or_convert()? ^ other.integer_or_convert()?,
        ));
        Ok(())
    }

    /// The value of `self ^ other`, on the two integers.
    pub fn bit_xor(&self, other: &Self) -> Result<Self, VariantError> {
        let mut answer = Self::Void;
        self.bit_xor_into(other, &mut answer)?;
        Ok(answer)
    }

    /// The value of `self << other`, written into `out`.
    #[inline(always)]
    pub(crate) fn shift_left_into(&self, other: &Self, out: &mut Self) -> Result<(), VariantError> {
        let value = self.integer_or_convert()?;
        let count = other.integer_or_convert()?;
        out.replace(Self::Integer(value.wrapping_shl(shift_count(count))));
        Ok(())
    }

    /// The value of `self << other`, on the two integers.
    pub fn shift_left(&self, other: &Self) -> Result<Self, VariantError> {
        let mut answer = Self::Void;
        self.shift_left_into(other, &mut answer)?;
        Ok(answer)
    }

    /// The value of `self >> other`, written into `out`.
    #[inline(always)]
    pub(crate) fn shift_right_into(
        &self,
        other: &Self,
        out: &mut Self,
    ) -> Result<(), VariantError> {
        let value = self.integer_or_convert()?;
        let count = other.integer_or_convert()?;
        out.replace(Self::Integer(value.wrapping_shr(shift_count(count))));
        Ok(())
    }

    /// The value of `self >> other`: an arithmetic shift, on the two
    /// integers.
    pub fn shift_right(&self, other: &Self) -> Result<Self, VariantError> {
        let mut answer = Self::Void;
        self.shift_right_into(other, &mut answer)?;
        Ok(answer)
    }

    /// The value of `self + 1`.
    ///
    /// The empty variant increments to the integer one, a text increments to
    /// the number it reads as, and an octet or an object has no increment.
    #[inline]
    pub fn increment(&self) -> Result<Self, VariantError> {
        match self {
            Self::Void => Ok(Self::Integer(1)),
            Self::Integer(value) => Ok(Self::Integer(value.wrapping_add(1))),
            Self::Real(value) => Ok(Self::Real(value + 1.0)),
            Self::String(_) => self.incremented_text(),
            Self::Octet(_) | Self::Object(_) => Err(self.refused(Target::Number)),
        }
    }

    /// The value of a text incremented: the number the text reads as, stepped
    /// by one.
    #[inline(never)]
    fn incremented_text(&self) -> Result<Self, VariantError> {
        Self::from(self.to_number()?).increment()
    }

    /// The value of `self - 1`.
    ///
    /// The empty variant decrements to the integer minus one, a text
    /// decrements to the number it reads as, and an octet or an object has no
    /// decrement.
    #[inline]
    pub fn decrement(&self) -> Result<Self, VariantError> {
        match self {
            Self::Void => Ok(Self::Integer(-1)),
            Self::Integer(value) => Ok(Self::Integer(value.wrapping_sub(1))),
            Self::Real(value) => Ok(Self::Real(value - 1.0)),
            Self::String(_) => self.decremented_text(),
            Self::Octet(_) | Self::Object(_) => Err(self.refused(Target::Number)),
        }
    }

    /// The value of a text decremented: the number the text reads as, stepped
    /// down by one.
    #[inline(never)]
    fn decremented_text(&self) -> Result<Self, VariantError> {
        Self::from(self.to_number()?).decrement()
    }

    /// The value of `-self`: the number the value reads as, negated.
    pub fn negate(&self) -> Result<Self, VariantError> {
        match self.to_number()? {
            Number::Integer(value) => Ok(Self::Integer(value.wrapping_neg())),
            Number::Real(value) => Ok(Self::Real(-value)),
        }
    }

    /// The value of `~self`: the complement of the integer the value reads
    /// as.
    pub fn complement(&self) -> Result<Self, VariantError> {
        Ok(Self::Integer(!self.to_integer()?))
    }

    /// Whether the two values are equal, as the `==` operator answers.
    ///
    /// Two values of one kind compare by that kind, and an object compares by
    /// its object handle. A text operand compares as text, so a number beside
    /// a text compares as the number's text. The empty variant equals the
    /// integer zero, the real zero and the empty text, and nothing else. A
    /// not-a-number is equal to nothing, and an octet is equal only to
    /// another octet.
    #[inline(always)]
    pub fn equals(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Integer(left), Self::Integer(right)) => left == right,
            (Self::String(left), Self::String(right)) => left == right,
            (Self::Real(left), Self::Real(right)) => left == right,
            (Self::Void, Self::Void) => true,
            _ => self.equals_other(other),
        }
    }

    /// Equality for pairs outside the common same-kind fast path.
    #[cold]
    #[inline(never)]
    fn equals_other(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Octet(left), Self::Octet(right)) => return left == right,
            (Self::Object(left), Self::Object(right)) => return left.same_object(right),
            _ => {}
        }
        // a text operand compares as text; a conversion the language refuses
        // makes the two unequal, because the comparison is asked for a truth
        if matches!(self, Self::String(_)) || matches!(other, Self::String(_)) {
            let (Ok(left), Ok(right)) = (self.to_string(), other.to_string()) else {
                return false;
            };
            return left == right;
        }
        match (self, other) {
            (Self::Void, Self::Integer(value)) | (Self::Integer(value), Self::Void) => *value == 0,
            (Self::Void, Self::Real(value)) | (Self::Real(value), Self::Void) => *value == 0.0,
            (Self::Integer(left), Self::Real(right)) | (Self::Real(right), Self::Integer(left)) => {
                *left as f64 == *right
            }
            _ => false,
        }
    }

    /// The order of the two values for the `<` and `>` operators.
    ///
    /// Two texts compare by code unit and two integers by value. Every other
    /// comparable pair compares as a real, so a text beside a number is read
    /// as a number. `None` is an unordered pair: one operand is a
    /// not-a-number, and both `<` and `>` answer false for it. An octet and
    /// an object are not ordered at all.
    #[inline(always)]
    pub fn compare(&self, other: &Self) -> Result<Option<Ordering>, VariantError> {
        match (self, other) {
            (Self::Integer(left), Self::Integer(right)) => Ok(Some(left.cmp(right))),
            (Self::Real(left), Self::Real(right)) => Ok(left.partial_cmp(right)),
            (Self::Integer(left), Self::Real(right)) => Ok((*left as f64).partial_cmp(right)),
            (Self::Real(left), Self::Integer(right)) => Ok(left.partial_cmp(&(*right as f64))),
            (Self::String(left), Self::String(right)) => Ok(Some(left.cmp(right))),
            _ => self.compare_as_real(other),
        }
    }

    /// The order of the two values when both are numbers.
    ///
    /// Two integers compare by value, and every other numeric pair compares as a
    /// real, so a not-a-number is an unordered pair. `None` for a pair
    /// [`Variant::compare`] answers: two texts compare by code unit, and a text
    /// beside a number is read as a number.
    #[inline(always)]
    pub fn order_numbers(&self, other: &Self) -> Option<Option<Ordering>> {
        match (self, other) {
            (Self::Integer(left), Self::Integer(right)) => Some(Some(left.cmp(right))),
            (Self::Integer(left), Self::Real(right)) => Some((*left as f64).partial_cmp(right)),
            (Self::Real(left), Self::Integer(right)) => Some(left.partial_cmp(&(*right as f64))),
            (Self::Real(left), Self::Real(right)) => Some(left.partial_cmp(right)),
            _ => None,
        }
    }

    /// The order of a pair [`Variant::order_numbers`] does not answer: a text
    /// beside a number is read as a number, and only a value that reads as a
    /// real is ordered at all.
    #[inline(never)]
    fn compare_as_real(&self, other: &Self) -> Result<Option<Ordering>, VariantError> {
        let left = self.to_real()?;
        let right = other.to_real()?;
        Ok(left.partial_cmp(&right))
    }
}

/// The pairs `+` does not answer from two numbers.
#[inline(never)]
fn add_other(left: &Variant, right: &Variant, out: &mut Variant) -> Result<(), VariantError> {
    match (left, right) {
        (Variant::String(text), Variant::Integer(number)) => {
            out.replace(Variant::String(text.concat_integer(*number)));
            return Ok(());
        }
        (Variant::Integer(number), Variant::String(text)) => {
            out.replace(Variant::String(TjsString::integer_concat(*number, text)));
            return Ok(());
        }
        (Variant::String(left), Variant::String(right)) => {
            out.replace(Variant::String(left.concat(right)));
            return Ok(());
        }
        _ => {}
    }
    if matches!(left, Variant::String(_)) || matches!(right, Variant::String(_)) {
        let left = left.to_string()?;
        let right = right.to_string()?;
        out.replace(Variant::String(left.concat(&right)));
        return Ok(());
    }
    if let (Variant::Octet(left), Variant::Octet(right)) = (left, right) {
        out.replace(Variant::Octet(Octet::from_two(
            left.as_slice(),
            right.as_slice(),
        )));
        return Ok(());
    }
    match (left, right) {
        (Variant::Void, Variant::Integer(_) | Variant::Real(_))
        | (Variant::Integer(_) | Variant::Real(_), Variant::Void) => {
            out.replace(if matches!(left, Variant::Void) {
                right.clone()
            } else {
                left.clone()
            });
            return Ok(());
        }
        _ => {}
    }
    out.replace(Variant::Real(left.to_real()? + right.to_real()?));
    Ok(())
}

/// The pairs `-` does not answer from two numbers.
#[inline(never)]
fn subtract_other(left: &Variant, right: &Variant, out: &mut Variant) -> Result<(), VariantError> {
    out.replace(Variant::from(
        left.to_number()?.subtract(right.to_number()?),
    ));
    Ok(())
}

/// The pairs `*` does not answer from two numbers.
#[inline(never)]
fn multiply_other(left: &Variant, right: &Variant, out: &mut Variant) -> Result<(), VariantError> {
    match (left, right) {
        (Variant::String(text), Variant::Integer(rhs)) => {
            match text.to_number() {
                Ok(Number::Integer(lhs)) => out.store_integer(lhs.wrapping_mul(*rhs)),
                Ok(Number::Real(lhs)) => out.store_real(lhs * (*rhs as f64)),
                Err(NumberError::NotANumber) => out.store_integer(0),
                Err(NumberError::RealOutOfRange) => return Err(left.refused(Target::Number)),
            }
            return Ok(());
        }
        (Variant::Integer(lhs), Variant::String(text)) => {
            match text.to_number() {
                Ok(Number::Integer(rhs)) => out.store_integer(lhs.wrapping_mul(rhs)),
                Ok(Number::Real(rhs)) => out.store_real((*lhs as f64) * rhs),
                Err(NumberError::NotANumber) => out.store_integer(0),
                Err(NumberError::RealOutOfRange) => return Err(right.refused(Target::Number)),
            }
            return Ok(());
        }
        _ => {}
    }
    out.replace(Variant::from(
        left.to_number()?.multiply(right.to_number()?),
    ));
    Ok(())
}

/// The pairs `/` does not answer from two numbers.
#[cold]
#[inline(never)]
fn divide_other(left: &Variant, right: &Variant, out: &mut Variant) -> Result<(), VariantError> {
    out.replace(Variant::Real(left.to_real()? / right.to_real()?));
    Ok(())
}

/// The integer a number converts to, with the language's truncation.
fn integer_of(number: Number) -> i64 {
    match number {
        Number::Integer(value) => value,
        Number::Real(value) => integer_of_real(value),
    }
}

/// The integer a real converts to, truncating toward zero.
///
/// Values outside the integer bounds and not-a-number both answer the lowest
/// integer.
fn integer_of_real(value: f64) -> i64 {
    if (i64::MIN as f64..i64::MAX as f64).contains(&value) {
        value as i64
    } else {
        i64::MIN
    }
}

/// The kind a refused conversion names as its target.
///
/// The words are the engine's: `int`, `real`, `string`, `octet`, `int/real`
/// and `Object`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target {
    /// An integer.
    Integer,
    /// A real number.
    Real,
    /// A text.
    Text,
    /// A byte string.
    Octet,
    /// A number: an integer or a real.
    Number,
    /// An object.
    Object,
}

impl Target {
    /// The word the engine's message names the kind with.
    pub fn name(self) -> &'static str {
        match self {
            Self::Integer => "int",
            Self::Real => "real",
            Self::Text => "string",
            Self::Octet => "octet",
            Self::Number => "int/real",
            Self::Object => "Object",
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// The message of a division by zero.
pub(crate) const DIVISION_BY_ZERO_MESSAGE: &str = "Division by zero";

/// The greatest number of code units the readable form of a value keeps.
const READABLE_LENGTH: usize = 512;

/// Cuts a readable form to the engine's length, with an ellipsis.
pub(crate) fn trim_readable(text: TjsString) -> TjsString {
    if text.len() <= READABLE_LENGTH {
        return text;
    }
    let mut units: Vec<u16> = text.as_utf16()[..READABLE_LENGTH - 3].to_vec();
    units.extend("...".encode_utf16());
    TjsString::from(units)
}

/// The message a refused conversion raises.
///
/// The value is already in its readable form, and the target is the kind the
/// conversion asked for.
pub fn conversion_message(value: &str, target: &str) -> String {
    format!("Cannot convert the variable type ({value} to {target})")
}

/// The shift count the hardware uses: the low six bits of the count.
fn shift_count(count: i64) -> u32 {
    (count & 63) as u32
}

/// The failure of a conversion or of an operator.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum VariantError {
    /// The value has no representation of the kind a conversion asked for.
    ///
    /// The value is the operand whose conversion was refused, in the readable
    /// form its message quotes: the operand that could not convert is the one a
    /// message names, never the one beside it.
    #[error("the value cannot be converted to {to}")]
    Convert {
        /// The kind the conversion asked for, in the target word.
        to: &'static str,
        /// The operand that has no such representation, in readable form.
        value: TjsString,
    },
    /// A division or a remainder has a divisor of zero.
    #[error("division by zero")]
    DivideByZero,
    /// An integer result does not fit a 64-bit integer.
    #[error("the integer result is out of range")]
    IntegerOutOfRange,
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;
    use std::mem::size_of;
    use std::rc::Rc;

    use super::{Closure, Dispatch, Target, Variant, VariantError, conversion_message};
    use crate::Tjs2Engine;
    use crate::TjsValue;
    use crate::vm::runtime::exec::Fault;
    use crate::vm::runtime::exec::op::refused_conversion;
    use crate::vm::runtime::exec::throw::{Unwind, message_of};
    use crate::vm::runtime::number::Number;
    use crate::vm::runtime::object::{CustomObject, MemberFlags, ObjectError};
    use crate::vm::runtime::octet::Octet;
    use crate::vm::runtime::string::TjsString;
    use crate::vm::runtime::test_support::vm_lock;

    /// A stand-in for an object of the object model.
    struct TestObject;

    impl Dispatch for TestObject {
        fn prop_get(
            &self,
            _name: &TjsString,
            _flags: MemberFlags,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<Variant, ObjectError> {
            Err(ObjectError::MemberNotFound)
        }

        fn prop_set(
            &self,
            _name: &TjsString,
            _flags: MemberFlags,
            _value: &Variant,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<(), ObjectError> {
            Err(ObjectError::MemberNotFound)
        }

        fn delete_member(
            &self,
            _name: &TjsString,
            _flags: MemberFlags,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<(), ObjectError> {
            Err(ObjectError::MemberNotFound)
        }

        fn enum_members(
            &self,
            _flags: MemberFlags,
            _callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
        ) -> Result<(), ObjectError> {
            Ok(())
        }

        fn is_instance_of(
            &self,
            _class: &TjsString,
            _objthis: Option<&dyn Dispatch>,
        ) -> Result<bool, ObjectError> {
            Ok(false)
        }

        fn class_names(&self) -> Vec<TjsString> {
            Vec::new()
        }

        fn is_valid(&self) -> bool {
            true
        }

        fn invalidate(&self) -> bool {
            false
        }

        fn add_class_name(&self, _name: &TjsString) -> Result<(), ObjectError> {
            Ok(())
        }
    }

    /// The object value over a dispatch.
    fn object_of(dispatch: &Rc<dyn Dispatch>) -> Variant {
        Variant::Object(Closure::new(Rc::clone(dispatch)))
    }

    /// The failure a conversion of `value` to `target` raises: the kind it
    /// asked for and the operand that could not be read as it.
    fn refused(value: &Variant, target: Target) -> VariantError {
        VariantError::Convert {
            to: target.name(),
            value: value.readable(),
        }
    }

    /// The answer of an operator as `kind: text`, so one comparison checks
    /// the kind and the text together.
    fn answered(value: Result<Variant, VariantError>) -> String {
        let value = value.expect("the operator does not raise here");
        let text = value.to_string().expect("the value has a text");
        format!("{}: {text}", value.type_name())
    }

    // reference/cpp/core/tjs2/tjsInterCodeExec.cpp:2602-2638
    #[test]
    fn the_kind_is_the_typeof_spelling() {
        assert_eq!(Variant::Void.type_name(), "void");
        assert_eq!(Variant::Integer(1).type_name(), "Integer");
        assert_eq!(Variant::Real(1.5).type_name(), "Real");
        assert_eq!(Variant::from("a").type_name(), "String");
        assert_eq!(Variant::from(Octet::new()).type_name(), "Octet");
        assert_eq!(Variant::Object(Closure::null()).type_name(), "Object");
    }

    // reference/cpp/core/tjs2/tjsVariant.cpp:213-249
    #[test]
    fn a_number_writes_its_text() {
        assert_eq!(Variant::Integer(-5).to_string(), Ok(TjsString::from("-5")));
        assert_eq!(Variant::Real(1.5).to_string(), Ok(TjsString::from("1.5")));
        assert_eq!(Variant::Real(0.0).to_string(), Ok(TjsString::from("+0.0")));
    }

    // reference/cpp/core/tjs2/tjsVariant.h:755-775
    // reference/cpp/core/tjs2/tjsVariant.h:862-879
    // reference/cpp/core/tjs2/tjsVariant.h:937-955
    #[test]
    fn the_empty_variant_converts_to_the_empty_text_and_zero() {
        assert_eq!(Variant::Void.to_string(), Ok(TjsString::new()));
        assert_eq!(Variant::Void.to_number(), Ok(Number::Integer(0)));
        assert_eq!(Variant::Void.to_integer(), Ok(0));
        assert_eq!(Variant::Void.to_real(), Ok(0.0));
    }

    // reference/cpp/core/tjs2/tjsVariant.h:881-903
    // reference/cpp/core/tjs2/tjsVariantString.cpp:481-493
    #[test]
    fn a_text_is_read_with_the_languages_number_rules() {
        assert_eq!(Variant::from("12.5").to_number(), Ok(Number::Real(12.5)));
        assert_eq!(Variant::from("12").to_number(), Ok(Number::Integer(12)));
        assert_eq!(Variant::from("12").to_integer(), Ok(12));
        assert_eq!(Variant::from("12.5").to_integer(), Ok(12));
        assert_eq!(Variant::from("12").to_real(), Ok(12.0));
        assert_eq!(Variant::from("1e3").to_real(), Ok(1000.0));
    }

    /// A text that is not a number is the integer zero, not a real zero and
    /// not an error.
    ///
    /// reference/cpp/core/tjs2/tjsVariantString.cpp:481-493
    #[test]
    fn a_text_that_is_not_a_number_is_the_integer_zero() {
        let word = Variant::from("abc");
        assert_eq!(word.to_number(), Ok(Number::Integer(0)));
        assert_eq!(word.to_integer(), Ok(0));
        assert_eq!(word.to_real(), Ok(0.0));
        assert!(matches!(word.to_number(), Ok(Number::Integer(0))));
    }

    // reference/cpp/core/tjs2/tjsVariant.h:862-879
    // reference/cpp/core/tjs2/tjsVariant.cpp:460-465
    #[test]
    fn a_real_conversion_has_the_machine_boundaries() {
        let _lock = vm_lock();
        let upper = i64::MAX as f64;
        let lower = i64::MIN as f64;
        for (expression, value) in [
            ("(real)9223372036854775807", upper),
            ("0x1.0000000000001p63", f64::from_bits(upper.to_bits() + 1)),
            ("0x1.fffffffffffffp62", f64::from_bits(upper.to_bits() - 1)),
            ("-0x1p63", lower),
            ("-0x1.0000000000001p63", f64::from_bits(lower.to_bits() + 1)),
            ("-0x1.fffffffffffffp62", f64::from_bits(lower.to_bits() - 1)),
            ("-0.0", -0.0),
            ("0.0 / 0.0", f64::NAN),
            ("1.0 / 0.0", f64::INFINITY),
            ("-1.0 / 0.0", f64::NEG_INFINITY),
            (
                "0x1.bc16d674ec800p+59",
                1_000_000_000_000_000_000_i64 as f64,
            ),
            (
                "0x1.c6bf526340007p+49",
                f64::from_bits(0x430c_6bf5_2634_0007),
            ),
            (
                "0x1.5af1d78b58c40p+66",
                f64::from_bits(0x4415_af1d_78b5_8c40),
            ),
        ] {
            let script = format!("function w(x) {{ return x; }}\nreturn (int)w({expression});");
            let engine = Tjs2Engine::new().expect("the compiled engine starts");
            let answer = engine
                .exec_script(&script, "real_integer_boundary")
                .expect("the compiled engine answers the conversion");
            drop(engine);
            let TjsValue::Integer(expected) = answer else {
                panic!("the compiled engine answered {answer:?} for {expression}");
            };
            assert_eq!(
                Variant::Real(value).to_integer(),
                Ok(expected),
                "the real {value:?} converts like {expression}"
            );
        }
    }

    // reference/cpp/core/tjs2/tjsVariant.h:810-841
    // reference/cpp/core/tjs2/tjsVariant.cpp:441-458
    #[test]
    fn an_octet_converts_only_to_an_octet() {
        let octet = Octet::from_slice(&[1, 2]);
        let value = Variant::from(octet.clone());
        assert_eq!(value.to_octet(), Ok(octet));
        assert_eq!(Variant::Void.to_octet(), Ok(Octet::new()));
        assert!(Variant::Integer(1).to_octet().is_err());
        assert!(Variant::from("a").to_octet().is_err());
        assert_eq!(value.to_string(), Err(refused(&value, Target::Text)));
        assert_eq!(value.to_number(), Err(refused(&value, Target::Number)));
        assert_eq!(value.to_integer(), Err(refused(&value, Target::Integer)));
        assert_eq!(value.to_real(), Err(refused(&value, Target::Real)));
    }

    /// The readable form is the engine's: the kind in parentheses and the
    /// value after it, trimmed to 512 units with an ellipsis, and the null
    /// object's form is the deterministic `(object 0x0:0x0)`.
    ///
    /// reference/cpp/core/tjs2/tjsUtils.cpp:78-90
    /// reference/cpp/core/tjs2/tjsUtils.cpp:111-173
    #[test]
    fn the_readable_form_is_the_engines() {
        assert_eq!(Variant::Void.readable(), TjsString::from("()"));
        assert_eq!(Variant::Integer(1).readable(), TjsString::from("(int)1"));
        assert_eq!(Variant::Real(1.5).readable(), TjsString::from("(real)1.5"));
        assert_eq!(
            Variant::from("a\n").readable(),
            TjsString::from("(string)\"a\\n\"")
        );
        assert_eq!(
            Variant::from(Octet::from_slice(&[1])).readable(),
            TjsString::from("(octet)<% 01 %>")
        );
        assert_eq!(
            Variant::Object(Closure::null()).readable(),
            TjsString::from("(object)(object 0x0:0x0)")
        );

        let long = Variant::from(Octet::from_slice(&[1; 174])).readable();
        let expected = format!("(octet)<% {}0...", "01 ".repeat(166));
        assert_eq!(long, TjsString::from(expected));
        assert_eq!(long.len(), 512);
    }

    /// A refused conversion's message quotes the value and the target word,
    /// and the target `Object` keeps its capital.
    ///
    /// reference/cpp/core/tjs2/tjsVariant.cpp:146-163
    /// reference/cpp/core/tjs2/tjsError.h:250-253
    #[test]
    fn a_conversion_message_names_the_value_and_the_target() {
        let null = Variant::Object(Closure::null());
        assert_eq!(
            conversion_message(&null.readable().to_string(), Target::Real.name()),
            "Cannot convert the variable type ((object)(object 0x0:0x0) to real)"
        );
        assert_eq!(
            conversion_message(&null.readable().to_string(), Target::Object.name()),
            "Cannot convert the variable type ((object)(object 0x0:0x0) to Object)"
        );
        assert_eq!(
            conversion_message(
                &Variant::from(Octet::from_slice(&[1]))
                    .readable()
                    .to_string(),
                Target::Text.name()
            ),
            "Cannot convert the variable type ((octet)<% 01 %> to string)"
        );
    }

    /// An object's text is its form: the two handles it carries, the first
    /// class name after each present handle, and `0x0` for an absent handle.
    ///
    /// reference/cpp/core/tjs2/tjsVariant.h:755-759
    /// reference/cpp/core/tjs2/tjsVariant.cpp:187-210
    /// reference/cpp/core/tjs2/tjsObject.cpp:1970-1983
    #[test]
    fn an_objects_text_is_its_form() {
        let dispatch: Rc<dyn Dispatch> = Rc::new(CustomObject::new([
            TjsString::from("Array"),
            TjsString::from("Object"),
        ]));
        let value = Variant::Object(Closure::bound(Rc::clone(&dispatch)));
        let address = format!("{:p}", Rc::as_ptr(&dispatch) as *const ());
        let expected = format!(
            "(object {address}[instance of class Array]:{address}[instance of class Array])"
        );
        assert_eq!(value.to_string(), Ok(TjsString::from(expected)));
        // the null object carries no handle, so its form holds two zeros
        let null = Variant::Object(Closure::null());
        assert_eq!(null.type_name(), "Object");
        assert_eq!(null.to_string(), Ok(TjsString::from("(object 0x0:0x0)")));
        assert!(Closure::null().is_null());
    }

    /// An object has no number: every numeric coercion raises.
    ///
    /// reference/cpp/core/tjs2/tjsVariant.h:866-867
    /// reference/cpp/core/tjs2/tjsVariant.h:886-887
    /// reference/cpp/core/tjs2/tjsVariant.h:941-942
    #[test]
    fn an_object_has_no_number() {
        let dispatch: Rc<dyn Dispatch> = Rc::new(TestObject);
        let value = object_of(&dispatch);
        assert_eq!(value.to_number(), Err(refused(&value, Target::Number)));
        assert_eq!(value.to_integer(), Err(refused(&value, Target::Integer)));
        assert_eq!(value.to_real(), Err(refused(&value, Target::Real)));
        let null = Variant::Object(Closure::null());
        assert!(null.to_number().is_err());
        assert!(null.to_integer().is_err());
        assert!(null.to_real().is_err());
        // and a null object is not the empty variant
        assert!(!null.equals(&Variant::Void));
        assert!(null.equals(&Variant::Object(Closure::null())));
    }

    // reference/cpp/core/tjs2/tjsVariant.cpp:1123-1202
    #[test]
    fn a_text_operand_concatenates() {
        assert_eq!(
            answered(Variant::from("a").add(&Variant::Integer(1))),
            "String: a1"
        );
        assert_eq!(
            answered(Variant::Integer(1).add(&Variant::from("a"))),
            "String: 1a"
        );
        assert_eq!(
            answered(Variant::from("5").add(&Variant::from("2"))),
            "String: 52"
        );
        assert_eq!(
            answered(Variant::from("a").add(&Variant::Void)),
            "String: a"
        );
        assert_eq!(
            answered(Variant::Real(1.5).add(&Variant::from("x"))),
            "String: 1.5x"
        );
        assert_eq!(
            answered(Variant::Void.add(&Variant::from("x"))),
            "String: x"
        );
        assert!(
            Variant::from("a")
                .add(&Variant::from(Octet::new()))
                .is_err()
        );
    }

    /// An octet has no text form, so adding one to a text is refused, and the
    /// message quotes the octet rather than the text beside it — whichever side
    /// the octet is on.
    ///
    /// reference/cpp/core/tjs2/tjsVariant.h:777-789
    /// reference/cpp/core/tjs2/tjsVariant.h:1208-1222
    /// The compiled engine aborts on this pair: its own text conversion
    /// dereferences a null string for an octet, which is a defect in the
    /// vendored tree that its owner leaves alone. The pair is therefore no
    /// corpus case and is pinned here.
    #[test]
    fn a_text_and_an_octet_name_the_octet() {
        let text = Variant::from("3.5");
        let octet = Variant::from(Octet::from_slice(&[1, 2]));
        for pair in [(&text, &octet), (&octet, &text)] {
            let unwind = refused_conversion(pair.0.add(pair.1).expect_err("the octet has no text"));
            assert_eq!(
                message_of(&unwind),
                "Cannot convert the variable type ((octet)<% 01 02 %> to string)"
            );
        }
    }

    // reference/cpp/core/tjs2/tjsVariant.cpp:1123-1202
    #[test]
    fn two_octets_join_and_an_octet_adds_to_no_number() {
        let joined = Variant::from(Octet::from_slice(&[1]))
            .add(&Variant::from(Octet::from_two(&[1], &[2])))
            .expect("an octet pairs with an octet");
        match joined {
            Variant::Octet(octet) => assert_eq!(octet.as_slice(), &[1, 1, 2]),
            other => panic!("the join is not an octet: {other:?}"),
        }
        assert!(
            Variant::from(Octet::new())
                .add(&Variant::Integer(1))
                .is_err()
        );
    }

    // reference/cpp/core/tjs2/tjsVariant.cpp:1106-1121
    // reference/cpp/core/tjs2/tjsVariant.cpp:1040-1055
    #[test]
    fn integer_arithmetic_wraps() {
        assert_eq!(
            answered(Variant::Integer(1).subtract(&Variant::Integer(2))),
            "Integer: -1"
        );
        assert_eq!(
            answered(Variant::Integer(3).multiply(&Variant::Integer(4))),
            "Integer: 12"
        );
        assert_eq!(
            answered(Variant::Integer(i64::MAX).add(&Variant::Integer(1))),
            "Integer: -9223372036854775808"
        );
        assert_eq!(
            answered(Variant::from("5").multiply(&Variant::from("2"))),
            "Integer: 10"
        );
        assert_eq!(
            answered(Variant::from("5").subtract(&Variant::Integer(2))),
            "Integer: 3"
        );
        assert_eq!(
            answered(Variant::Integer(1).add(&Variant::Real(0.5))),
            "Real: 1.5"
        );
    }

    // reference/cpp/core/tjs2/tjsVariant.cpp:1019-1027
    // reference/cpp/core/tjs2/tjsVariant.cpp:1029-1038
    // reference/cpp/core/tjs2/tjsVariant.cpp:1008-1017
    #[test]
    fn division_is_real_and_the_integer_forms_raise_on_zero() {
        assert_eq!(
            answered(Variant::Integer(7).divide(&Variant::Integer(2))),
            "Real: 3.5"
        );
        assert_eq!(
            answered(Variant::Integer(6).divide(&Variant::Integer(3))),
            "Real: 2"
        );
        assert_eq!(
            answered(Variant::Integer(7).idivide(&Variant::Integer(2))),
            "Integer: 3"
        );
        assert_eq!(
            answered(Variant::Integer(7).remainder(&Variant::Integer(3))),
            "Integer: 1"
        );
        assert_eq!(
            answered(Variant::Integer(-7).remainder(&Variant::Integer(3))),
            "Integer: -1"
        );
        assert!(matches!(
            Variant::Integer(1).idivide(&Variant::Integer(0)),
            Err(VariantError::DivideByZero)
        ));
        assert!(matches!(
            Variant::Integer(1).remainder(&Variant::Integer(0)),
            Err(VariantError::DivideByZero)
        ));
        assert!(matches!(
            Variant::Integer(i64::MIN).idivide(&Variant::Integer(-1)),
            Err(VariantError::IntegerOutOfRange)
        ));
        assert!(matches!(
            Variant::Real(1.0).divide(&Variant::Real(0.0)),
            Ok(Variant::Real(value)) if value.is_infinite()
        ));
    }

    /// An empty variant beside a number keeps the number's kind, and two
    /// empty variants add as a real.
    ///
    /// reference/cpp/core/tjs2/tjsVariant.cpp:1123-1202
    #[test]
    fn a_void_operand_keeps_the_other_kind() {
        assert_eq!(
            answered(Variant::Void.add(&Variant::Integer(1))),
            "Integer: 1"
        );
        assert_eq!(
            answered(Variant::Integer(1).add(&Variant::Void)),
            "Integer: 1"
        );
        assert_eq!(
            answered(Variant::Void.add(&Variant::Real(1.5))),
            "Real: 1.5"
        );
        assert_eq!(
            answered(Variant::Real(1.5).add(&Variant::Void)),
            "Real: 1.5"
        );
        assert_eq!(answered(Variant::Void.add(&Variant::Void)), "Real: +0.0");
        assert_eq!(
            answered(Variant::Void.subtract(&Variant::Integer(1))),
            "Integer: -1"
        );
    }

    // reference/cpp/core/tjs2/tjsVariant.cpp:928-934
    // reference/cpp/core/tjs2/tjsVariant.cpp:968-1006
    #[test]
    fn the_bitwise_family_is_integer() {
        assert_eq!(
            answered(Variant::Integer(6).bit_and(&Variant::Integer(3))),
            "Integer: 2"
        );
        assert_eq!(
            answered(Variant::Integer(6).bit_or(&Variant::Integer(3))),
            "Integer: 7"
        );
        assert_eq!(
            answered(Variant::Integer(6).bit_xor(&Variant::Integer(3))),
            "Integer: 5"
        );
        assert_eq!(
            answered(Variant::from("6").bit_and(&Variant::Integer(3))),
            "Integer: 2"
        );
        assert_eq!(
            answered(Variant::Integer(1).shift_left(&Variant::Integer(4))),
            "Integer: 16"
        );
        assert_eq!(
            answered(Variant::Integer(-8).shift_right(&Variant::Integer(1))),
            "Integer: -4"
        );
        // the count is the hardware's: the low six bits
        assert_eq!(
            answered(Variant::Integer(1).shift_left(&Variant::Integer(64))),
            "Integer: 1"
        );
        assert_eq!(answered(Variant::Integer(5).complement()), "Integer: -6");
    }

    // reference/cpp/core/tjs2/tjsVariant.cpp:936-966
    #[test]
    fn increment_and_decrement() {
        assert_eq!(answered(Variant::Void.increment()), "Integer: 1");
        assert_eq!(answered(Variant::Void.decrement()), "Integer: -1");
        assert_eq!(answered(Variant::from("5").increment()), "Integer: 6");
        assert_eq!(answered(Variant::from("1.5").decrement()), "Real: 0.5");
        assert_eq!(answered(Variant::Real(1.5).increment()), "Real: 2.5");
        for answer in [
            Variant::from(Octet::new()).increment(),
            Variant::from(Octet::new()).decrement(),
        ] {
            assert!(matches!(
                answer,
                Err(VariantError::Convert { to, .. }) if to == Target::Number.name()
            ));
        }
    }

    // reference/cpp/core/tjs2/tjsVariant.cpp:1057-1071
    // reference/cpp/core/tjs2/tjsVariant.cpp:1091-1104
    #[test]
    fn negation_and_the_complement() {
        assert_eq!(answered(Variant::Integer(5).negate()), "Integer: -5");
        assert_eq!(answered(Variant::Void.negate()), "Integer: 0");
        assert_eq!(answered(Variant::from("5").negate()), "Integer: -5");
        assert_eq!(answered(Variant::from("abc").negate()), "Integer: 0");
        assert_eq!(answered(Variant::Real(1.5).negate()), "Real: -1.5");
        assert_eq!(answered(Variant::Integer(-6).complement()), "Integer: 5");
        assert!(Variant::from(Octet::new()).negate().is_err());
    }

    // reference/cpp/core/tjs2/tjsVariant.cpp:665-804
    #[test]
    fn equals_follows_the_reference_order() {
        assert!(Variant::Integer(1).equals(&Variant::Integer(1)));
        assert!(Variant::Integer(1).equals(&Variant::Real(1.0)));
        assert!(!Variant::Integer(1).equals(&Variant::Real(1.5)));
        // a text operand compares as text
        assert!(Variant::from("10").equals(&Variant::Integer(10)));
        assert!(!Variant::from("10").equals(&Variant::Integer(9)));
        assert!(!Variant::from("a").equals(&Variant::Integer(0)));
        assert!(Variant::from("a").equals(&Variant::from("a")));
        assert!(!Variant::from("a").equals(&Variant::from("A")));
        // the empty variant equals the integer zero and the empty text
        assert!(Variant::Void.equals(&Variant::Integer(0)));
        assert!(Variant::Void.equals(&Variant::Real(0.0)));
        assert!(Variant::Void.equals(&Variant::from("")));
        assert!(!Variant::Void.equals(&Variant::Integer(1)));
        assert!(!Variant::Void.equals(&Variant::from(Octet::new())));
        assert!(!Variant::Void.equals(&Variant::Object(Closure::null())));
        // an octet equals only an octet
        assert!(
            Variant::from(Octet::from_slice(&[1])).equals(&Variant::from(Octet::from_slice(&[1])))
        );
        assert!(!Variant::from(Octet::from_slice(&[1])).equals(&Variant::Integer(1)));
        // a not-a-number is equal to nothing
        assert!(!Variant::Real(f64::NAN).equals(&Variant::Real(f64::NAN)));
        assert!(Variant::Real(f64::INFINITY).equals(&Variant::Real(f64::INFINITY)));
        assert!(!Variant::Real(f64::INFINITY).equals(&Variant::Real(f64::NEG_INFINITY)));
    }

    // reference/cpp/core/tjs2/tjsVariant.cpp:856-910
    #[test]
    fn the_order_of_a_text_and_a_number_is_numeric() {
        assert_eq!(
            Variant::from("10").compare(&Variant::Integer(9)),
            Ok(Some(Ordering::Greater))
        );
        assert_eq!(
            Variant::from("10").compare(&Variant::Integer(10)),
            Ok(Some(Ordering::Equal))
        );
        assert_eq!(
            Variant::from("abc").compare(&Variant::Integer(1)),
            Ok(Some(Ordering::Less))
        );
        // two texts compare by code unit
        assert_eq!(
            Variant::from("abc").compare(&Variant::from("abd")),
            Ok(Some(Ordering::Less))
        );
        assert_eq!(
            Variant::from("a").compare(&Variant::from("A")),
            Ok(Some(Ordering::Greater))
        );
        // two integers compare by value, mixed kinds as reals
        assert_eq!(
            Variant::Integer(2).compare(&Variant::Integer(10)),
            Ok(Some(Ordering::Less))
        );
        assert_eq!(
            Variant::Integer(2).compare(&Variant::Real(2.5)),
            Ok(Some(Ordering::Less))
        );
        // a not-a-number orders nothing
        assert_eq!(
            Variant::Real(f64::NAN).compare(&Variant::Real(1.0)),
            Ok(None)
        );
        // an octet and an object are not ordered
        assert!(
            Variant::from(Octet::new())
                .compare(&Variant::Integer(1))
                .is_err()
        );
        assert!(
            Variant::Object(Closure::null())
                .compare(&Variant::Integer(1))
                .is_err()
        );
    }

    /// Two object values are equal when they are the same object.
    ///
    /// reference/cpp/core/tjs2/tjsVariant.cpp:733-745
    #[test]
    fn two_objects_compare_by_identity() {
        let first: Rc<dyn Dispatch> = Rc::new(TestObject);
        let second: Rc<dyn Dispatch> = Rc::new(TestObject);
        let value = object_of(&first);
        assert!(value.equals(&object_of(&first)));
        assert!(!value.equals(&object_of(&second)));
    }

    /// A register write releases the value the register held, exactly once, and
    /// never the value it takes.
    ///
    /// reference/cpp/core/tjs2/tjsVariant.cpp:381-401
    /// reference/cpp/core/tjs2/tjsVariant.cpp:470-520
    #[test]
    fn a_register_write_releases_the_value_it_held() {
        let held: Rc<dyn Dispatch> = Rc::new(TestObject);
        let taken: Rc<dyn Dispatch> = Rc::new(TestObject);
        let mut register = Variant::Object(Closure::new(Rc::clone(&held)));
        assert_eq!(Rc::strong_count(&held), 2);
        register.replace(Variant::Object(Closure::new(Rc::clone(&taken))));
        // the value the register held is released, the one it took is not
        assert_eq!(Rc::strong_count(&held), 1);
        assert_eq!(Rc::strong_count(&taken), 2);
        // and the register holds the value it took
        match &register {
            Variant::Object(closure) => {
                assert!(closure.same_object(&Closure::new(Rc::clone(&taken))));
            }
            other => panic!("expected an object, got {other:?}"),
        }
    }

    /// A value is two words: its tag and the widest payload it carries.
    ///
    /// Every register read, register write, argument and block copy moves a
    /// value, so a payload that grows costs an instruction stream.
    #[test]
    fn a_value_is_two_words() {
        assert_eq!(size_of::<TjsString>(), size_of::<usize>());
        assert_eq!(size_of::<Octet>(), size_of::<usize>());
        assert_eq!(size_of::<Closure>(), size_of::<usize>());
        assert_eq!(size_of::<Variant>(), 2 * size_of::<usize>());
        assert_eq!(size_of::<Variant>(), 16);
    }

    /// The failure a fallible operation hands back: its reason, the value a
    /// failure may name, and the frames it passed. The reason is static and the
    /// rest travels in a box made by the first part, so a failure is its reason
    /// and one pointer, and a value and a failure travel together in no more
    /// than the failure's own size.
    const _: () = {
        assert!(size_of::<Fault>() == 24);
        assert!(size_of::<Unwind>() == 32);
        assert!(size_of::<Result<Variant, Unwind>>() == 32);
    };
}
