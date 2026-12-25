//! The array object: a dense sequence of values with the class's members.
//!
//! An array's elements are its own storage, not member-map entries. An index
//! reads, writes and deletes a position in a sequence: a write past the end
//! grows the sequence with empty values, an element removed by index takes the
//! tail with it, and the count is the number of positions, holes included. A
//! hole is an element holding the empty value; a position past the end reads as
//! the empty value too, but it is not present. The two stay apart because a
//! read that requires the member to exist answers the hole and refuses the
//! position past the end.
//!
//! A member name that is not an index is an ordinary named member and lives in
//! the object model's [`CustomObject`], whose member map owns the named-member
//! rules: the property seam, the hidden and static flags, and the enumeration
//! order. The array adds the index space to that surface and the operations
//! the class publishes.
//!
//! # The index name
//!
//! A name names an index when it is spaces, an optional sign, more spaces, at
//! least one digit, then digits and periods, then spaces, and nothing else; the
//! index is the integer the digits before the first period read as. A negative
//! index counts from the end. The conversion is checked: a name whose digits do
//! not fit a 64-bit integer is a typed error, never a wrapped index.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::rc::{Rc, Weak};

use super::dictionary::{
    ClassNames, Container, StructError, container_kind, copy_value, member_error,
    read_struct_stream, structure_binary, structure_text,
};
use super::natives::conversion_error;
use super::number::Number;
use super::object::{CustomObject, MemberFlags, ObjectError};
use super::object::{Dispatch, PropertyCall};
use super::octet_pack::{self, PackError};
use super::stream;
use super::string::TjsString;
use super::variant::{Closure, Target, Variant, VariantError, conversion_message};
use crate::vm::runtime::exec::Raise;
use crate::vm::runtime::exec::op::discern_equals;
use crate::vm::runtime::exec::throw::{self, Unwind};

/// The class name an array answers to.
pub const CLASS_NAME: &str = "Array";

/// The private member an array asks a pattern object for its split entry.
///
/// A regular-expression pattern holds the compiled expression, so the split
/// asks the object rather than turning it into a text.
pub(crate) const SPLIT_INTERFACE: &str = "\u{1}split";

/// The line break a text save writes after every element.
const LINE_BREAK: &str = "\r\n";

/// The name a call names when it gives the sort a comparator.
///
/// A comparator sort is served before the member surface is asked, so the name
/// is tested before anything is looked up, and the table's own row spells it
/// the same way.
const SORT_MEMBER: &str = "sort";

/// The members the class publishes.
///
/// The table is the one place the names live. A member answers the fewest
/// parameters its call accepts, and the two properties take none. The
/// operations themselves are [`ArrayObject`]'s methods.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArrayMember {
    /// Loads a text file, one element per line.
    Load,
    /// Loads a structured file.
    LoadStruct,
    /// Saves the elements as text, one per line.
    Save,
    /// Saves the elements as structured text or as a structure.
    SaveStruct,
    /// Splits a text around delimiters into elements.
    Split,
    /// Joins the elements into one text.
    Join,
    /// Sorts the elements.
    Sort,
    /// Reverses the order of the elements.
    Reverse,
    /// Copies another object's elements.
    Assign,
    /// Copies a structured object's members as name and value pairs.
    AssignStruct,
    /// Removes every element.
    Clear,
    /// Removes one element by position.
    Erase,
    /// Removes the elements equal to a value.
    Remove,
    /// Inserts a value at a position.
    Insert,
    /// Appends a value and answers its position.
    Add,
    /// Appends values and answers the new count.
    Push,
    /// Removes and answers the last element.
    Pop,
    /// Removes and answers the first element.
    Shift,
    /// Inserts values at the front and answers the new count.
    Unshift,
    /// Answers the position of the first element equal to a value.
    Find,
    /// Packs values into an octet.
    Pack,
    /// The number of elements.
    Count,
    /// The number of elements, spelled the other way.
    Length,
}

/// One row of the class's member table.
struct ClassMember {
    /// The member the name denotes.
    member: ArrayMember,
    /// The name the class publishes.
    name: &'static str,
    /// The fewest parameters a call accepts; `None` for a property.
    min_params: Option<usize>,
}

/// The class's member table, in the order the class registers the members.
const CLASS_MEMBERS: &[ClassMember] = &[
    ClassMember {
        member: ArrayMember::Load,
        name: "load",
        min_params: Some(1),
    },
    ClassMember {
        member: ArrayMember::LoadStruct,
        name: "loadStruct",
        min_params: Some(1),
    },
    ClassMember {
        member: ArrayMember::Save,
        name: "save",
        min_params: Some(1),
    },
    ClassMember {
        member: ArrayMember::SaveStruct,
        name: "saveStruct",
        min_params: Some(1),
    },
    ClassMember {
        member: ArrayMember::Split,
        name: "split",
        min_params: Some(2),
    },
    ClassMember {
        member: ArrayMember::Join,
        name: "join",
        min_params: Some(1),
    },
    ClassMember {
        member: ArrayMember::Sort,
        name: SORT_MEMBER,
        min_params: Some(0),
    },
    ClassMember {
        member: ArrayMember::Reverse,
        name: "reverse",
        min_params: Some(0),
    },
    ClassMember {
        member: ArrayMember::Assign,
        name: "assign",
        min_params: Some(1),
    },
    ClassMember {
        member: ArrayMember::AssignStruct,
        name: "assignStruct",
        min_params: Some(1),
    },
    ClassMember {
        member: ArrayMember::Clear,
        name: "clear",
        min_params: Some(0),
    },
    ClassMember {
        member: ArrayMember::Erase,
        name: "erase",
        min_params: Some(1),
    },
    ClassMember {
        member: ArrayMember::Remove,
        name: "remove",
        min_params: Some(1),
    },
    ClassMember {
        member: ArrayMember::Insert,
        name: "insert",
        min_params: Some(2),
    },
    ClassMember {
        member: ArrayMember::Add,
        name: "add",
        min_params: Some(1),
    },
    ClassMember {
        member: ArrayMember::Push,
        name: "push",
        min_params: Some(0),
    },
    ClassMember {
        member: ArrayMember::Pop,
        name: "pop",
        min_params: Some(0),
    },
    ClassMember {
        member: ArrayMember::Shift,
        name: "shift",
        min_params: Some(0),
    },
    ClassMember {
        member: ArrayMember::Unshift,
        name: "unshift",
        min_params: Some(0),
    },
    ClassMember {
        member: ArrayMember::Find,
        name: "find",
        min_params: Some(1),
    },
    ClassMember {
        member: ArrayMember::Pack,
        name: "pack",
        min_params: Some(1),
    },
    ClassMember {
        member: ArrayMember::Count,
        name: "count",
        min_params: None,
    },
    ClassMember {
        member: ArrayMember::Length,
        name: "length",
        min_params: None,
    },
];

impl ArrayMember {
    /// The member `name` denotes, or `None` when it names no class member.
    pub fn lookup(name: &TjsString) -> Option<Self> {
        CLASS_MEMBERS
            .iter()
            .find(|spec| name.len() == spec.name.len() && name.eq_str(spec.name))
            .map(|spec| spec.member)
    }

    /// The names the class publishes, in the order it registers them.
    pub fn names() -> impl Iterator<Item = &'static str> {
        CLASS_MEMBERS.iter().map(|spec| spec.name)
    }

    /// The bit the instance's deleted-member set uses for this member.
    fn bit(self) -> u32 {
        1u32 << (self as u32)
    }

    /// The name the class publishes for this member.
    pub fn name(self) -> &'static str {
        CLASS_MEMBERS
            .iter()
            .find(|spec| spec.member == self)
            .map(|spec| spec.name)
            .unwrap_or("")
    }

    /// The fewest parameters a call to the member accepts.
    ///
    /// `None` for a property, which takes none and is read and written rather
    /// than called.
    pub fn min_params(self) -> Option<usize> {
        CLASS_MEMBERS
            .iter()
            .find(|spec| spec.member == self)
            .and_then(|spec| spec.min_params)
    }

    /// Calls the member on `array` with `arguments`.
    ///
    /// A member whose answer is the receiver — a save, a load, a split —
    /// answers the array the call reached: the same elements, the same member
    /// surface and the same identity, not a copy of it and not the empty value.
    ///
    /// # Errors
    ///
    /// [`ObjectError::ParameterCount`] when the call gives fewer arguments than
    /// the member needs, [`ObjectError::CallNotServed`] when the member is a
    /// property or the operation refused the call, and the operation's own
    /// failure otherwise. A save or a load the form refuses carries the text
    /// the form reports to a script.
    pub fn call(self, array: &ArrayObject, arguments: &[Variant]) -> Result<Variant, ObjectError> {
        let Some(required) = self.min_params() else {
            return Err(ObjectError::NotImplemented);
        };
        if arguments.len() < required {
            return Err(ObjectError::ParameterCount);
        }
        match self {
            Self::Load => {
                let name = text_argument(Some(&arguments[0]))?;
                let mode = text_argument(arguments.get(1))?;
                array
                    .load(&name, &mode)
                    .map_err(StructError::into_dispatch_error)?;
                Ok(array.receiver())
            }
            Self::LoadStruct => {
                let name = text_argument(Some(&arguments[0]))?;
                let mode = text_argument(arguments.get(1))?;
                array
                    .load_struct(&name, &mode)
                    .map_err(StructError::into_dispatch_error)
            }
            Self::Save => {
                let name = text_argument(Some(&arguments[0]))?;
                let mode = text_argument(arguments.get(1))?;
                array
                    .save(&name, &mode)
                    .map_err(StructError::into_dispatch_error)?;
                Ok(array.receiver())
            }
            Self::SaveStruct => {
                let name = text_argument(Some(&arguments[0]))?;
                let mode = text_argument(arguments.get(1))?;
                array
                    .save_struct(&name, &mode)
                    .map_err(StructError::into_dispatch_error)?;
                Ok(array.receiver())
            }
            Self::AssignStruct => {
                array
                    .assign_struct(&arguments[0])
                    .map_err(StructError::into_dispatch_error)?;
                Ok(Variant::Void)
            }
            Self::Split => {
                let purge = arguments.get(3).cloned().unwrap_or(Variant::Void);
                array
                    .split(&arguments[0], &arguments[1], &purge)
                    .map_err(object_error)?;
                Ok(array.receiver())
            }
            Self::Join => {
                let delimiter = arguments[0]
                    .to_string()
                    .map_err(|error| object_error(conversion(error)))?;
                let purge = match arguments.get(2) {
                    Some(value) => truthy(value).map_err(object_error)?,
                    None => false,
                };
                Ok(Variant::String(
                    array.join(&delimiter, purge).map_err(object_error)?,
                ))
            }
            Self::Sort => {
                let order = match arguments.first() {
                    None | Some(Variant::Void) => SortOrder::Ascending,
                    // a comparator is code, and a member surface has no frame
                    // to run code in: the call machinery runs this call before
                    // it asks the surface (`ComparatorSort`)
                    Some(Variant::Object(_)) => return Err(ObjectError::CallNotServed),
                    Some(value) => {
                        let text = value
                            .to_string()
                            .map_err(|error| object_error(conversion(error)))?;
                        let letter = text
                            .as_utf16()
                            .first()
                            .and_then(|unit| char::from_u32(u32::from(*unit)));
                        SortOrder::from_letter(letter)
                    }
                };
                let stable = match arguments.get(1) {
                    Some(value) => truthy(value).map_err(object_error)?,
                    None => false,
                };
                array.sort(order, stable).map_err(object_error)?;
                Ok(Variant::Void)
            }
            Self::Reverse => {
                array.reverse().map_err(object_error)?;
                Ok(Variant::Void)
            }
            Self::Assign => {
                assign_from(array, &arguments[0])?;
                Ok(Variant::Void)
            }
            Self::Clear => {
                array.clear().map_err(object_error)?;
                Ok(Variant::Void)
            }
            Self::Erase => {
                let index = i64::from(integer32_argument(&arguments[0])?);
                array.erase(index).map_err(object_error)?;
                Ok(Variant::Void)
            }
            Self::Remove => {
                let all = match arguments.get(1) {
                    Some(value) => truthy(value).map_err(object_error)?,
                    None => true,
                };
                let removed = array.remove(&arguments[0], all).map_err(object_error)?;
                let removed = i64::try_from(removed).map_err(|_| ObjectError::CallNotServed)?;
                Ok(Variant::from(removed))
            }
            Self::Insert => {
                let index = i64::from(integer32_argument(&arguments[0])?);
                array
                    .insert(index, arguments[1].clone())
                    .map_err(object_error)?;
                Ok(Variant::Void)
            }
            Self::Add => {
                let index = array.append(arguments[0].clone()).map_err(object_error)?;
                let index = i64::try_from(index).map_err(|_| ObjectError::CallNotServed)?;
                Ok(Variant::from(index))
            }
            Self::Push => {
                let length = array.push(arguments).map_err(object_error)?;
                let length = i64::try_from(length).map_err(|_| ObjectError::CallNotServed)?;
                Ok(Variant::from(length))
            }
            Self::Pop => array.pop().map_err(object_error),
            Self::Shift => array.shift().map_err(object_error),
            Self::Unshift => {
                let length = array.unshift(arguments).map_err(object_error)?;
                let length = i64::try_from(length).map_err(|_| ObjectError::CallNotServed)?;
                Ok(Variant::from(length))
            }
            Self::Find => {
                let start = match arguments.get(1) {
                    Some(value) => i64::from(integer32_argument(value)?),
                    None => 0,
                };
                let found = array.find(&arguments[0], start).map_err(object_error)?;
                Ok(Variant::from(found))
            }
            Self::Pack => {
                // The template is a text, and it is read only once it is one: a
                // value of another kind is the engine's invalid argument, not
                // a text its characters are taken from.
                let Variant::String(format) = &arguments[0] else {
                    return Err(invalid_parameter());
                };
                array.pack(format).map_err(object_error)
            }
            Self::Count | Self::Length => Err(ObjectError::NotImplemented),
        }
    }
}

/// The order an array's elements are sorted in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SortOrder {
    /// Normal ascending: two texts compare by code unit, every other pair as
    /// numbers.
    Ascending,
    /// Normal descending.
    Descending,
    /// Numeric ascending: two texts are read as numbers first.
    NumericAscending,
    /// Numeric descending.
    NumericDescending,
    /// Text ascending: every value compares by its text.
    TextAscending,
    /// Text descending.
    TextDescending,
}

impl SortOrder {
    /// The order a sort letter names.
    ///
    /// `-`, `0`, `9`, `a` and `z` name the descending, numeric ascending,
    /// numeric descending, text ascending and text descending orders; every
    /// other letter, and no letter at all, is the normal ascending order.
    pub fn from_letter(letter: Option<char>) -> Self {
        match letter {
            Some('-') => Self::Descending,
            Some('0') => Self::NumericAscending,
            Some('9') => Self::NumericDescending,
            Some('a') => Self::TextAscending,
            Some('z') => Self::TextDescending,
            _ => Self::Ascending,
        }
    }
}

/// A `sort` call whose order is a comparator rather than a letter.
///
/// The comparator is code as well as a value, and an array's member surface has
/// no frame to run code in, so the call is published here and the caller that
/// has the machine runs it. The answer the comparator gives is read the way the
/// call's own flag is read, and not as a sign: a nonzero answer means the first
/// element goes first, so an answer of `-1` and an answer of `1` both order the
/// first element before the second.
pub struct ComparatorSort {
    /// The comparator the call names.
    comparator: Closure,
    /// The value the call gave as the stable flag, read when the sort runs.
    stable: Variant,
}

impl ComparatorSort {
    /// The comparator sort a call asks for, when it asks for one.
    ///
    /// `None` for a call that names another member, for one whose order is not
    /// an object, and for an object that publishes no elements as an array:
    /// those calls are the member surface's own and run no code.
    pub fn parse(name: &TjsString, receiver: &dyn Dispatch, arguments: &[Variant]) -> Option<Self> {
        if !name.eq_str(SORT_MEMBER) {
            return None;
        }
        let Some(Variant::Object(comparator)) = arguments.first() else {
            return None;
        };
        if container_kind(receiver) != Some(Container::Array) {
            return None;
        }
        Some(Self {
            comparator: comparator.clone(),
            stable: match arguments.get(1) {
                Some(value) => value.clone(),
                None => Variant::Void,
            },
        })
    }

    /// Sorts the elements `receiver` publishes by the comparator.
    ///
    /// `call` runs the comparator: it takes the comparator's value and one pair
    /// of elements, and answers what the comparator answered or the failure the
    /// code left. The elements are the index space the array publishes, read
    /// before the sort and written back as it goes: a comparator that raises
    /// stops the sort and leaves the partial ordering the algorithm reached.
    pub fn sort(
        &self,
        receiver: &dyn Dispatch,
        call: &mut ComparatorCall<'_>,
    ) -> Result<Variant, SortFailure> {
        let stable = truthy(&self.stable).map_err(refused)?;
        let mut values = elements_of(receiver)?;
        let original = values.clone();
        let comparator = &self.comparator;
        let mut before = |left: &Variant, right: &Variant| -> Result<bool, SortFailure> {
            let arguments = [left.clone(), right.clone()];
            let answer = call(&Variant::Object(comparator.clone()), &arguments)?;
            truthy(&answer).map_err(refused)
        };
        let ordered = if stable {
            stable_sort_values(&mut values, &mut before, &|| {
                refused(ArrayError::LengthOutOfRange)
            })
        } else {
            sort_values(&mut values, &mut before)
        };
        match ordered {
            Ok(()) => store_elements(receiver, &values)?,
            // A sort of the array's own items leaves the permutation it reached
            // when a comparator raises. Write only the positions the walk changed
            // back before the raise leaves: a write cannot replace the raise.
            Err(failure) => match store_changed_elements(receiver, &original, &values) {
                Ok(()) | Err(_) => return Err(failure),
            },
        }
        Ok(Variant::Void)
    }
}

/// The failure of a sort whose order is a comparator.
///
/// The two are told apart because they leave the call by different routes: a
/// refusal is the member's own failure, which the caller reports the way it
/// reports every member call, and a raise is the code's, which a script can
/// catch.
#[derive(Debug)]
pub enum SortFailure {
    /// The array's own rule refused the call.
    Refused(ObjectError),
    /// The comparator raised.
    Raised(Unwind),
}

/// The call a comparator is reached through.
///
/// The value is the comparator the call named, and the list is one pair of
/// elements; the answer is what the comparator answered, or the failure the
/// code left.
pub type ComparatorCall<'a> = dyn FnMut(&Variant, &[Variant]) -> Result<Variant, SortFailure> + 'a;

/// The failure a source with no object form raises when a member converts it.
///
/// The message quotes the source value and the object target the way the
/// engine's variant conversion failure does.
fn object_conversion_error(value: &Variant) -> ObjectError {
    conversion_error(VariantError::Convert {
        to: Target::Object.name(),
        value: value.readable(),
    })
}

/// The failure a sort of an array's own rule refuses a call with.
fn refused(error: ArrayError) -> SortFailure {
    SortFailure::Refused(object_error(error))
}

/// The failure of an array operation.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum ArrayError {
    /// The array has been invalidated.
    #[error("the array is invalid")]
    InvalidObject,

    /// A position is outside the range an operation accepts.
    #[error("the index is out of range")]
    IndexOutOfRange,

    /// A requested length cannot be held.
    #[error("the length is out of range")]
    LengthOutOfRange,

    /// The element storage could not be allocated.
    #[error("the element storage could not be allocated")]
    AllocationFailed,

    /// A value cannot be converted where the operation needs it.
    #[error("{message}")]
    Convert {
        /// The conversion that failed.
        #[source]
        error: VariantError,
        /// The message the failed conversion raises.
        message: TjsString,
    },

    /// The pack format refused the call.
    #[error("the pack format refused the call")]
    Pack(#[from] PackError),

    /// The split pattern's own surface refused the call.
    #[error("the split pattern refused the call: {0}")]
    Dispatch(#[from] ObjectError),
}

/// The elements of one array and the member surface that names them.
///
/// Every handle a value carries points at this state, so the array is one
/// object however many handles name it: the member surface owns the identity,
/// and the elements of one handle are the elements of every other.
///
/// The elements are behind a [`RefCell`] because the dispatch surface takes
/// `&self` and an index write changes the sequence. The named members are the
/// object model's [`CustomObject`], which owns their map, their properties and
/// their enumeration order.
struct ArrayState {
    /// The elements, in index order.
    elements: RefCell<Vec<Variant>>,
    /// The named members and the object's identity.
    members: CustomObject,
    /// The class members this instance has had deleted from it.
    ///
    /// A native class copies its members onto each instance, so deleting one
    /// removes that instance's copy rather than hiding the class's table.
    deleted: Cell<u32>,
}

/// An array object: a dense sequence of values and the class's member surface.
pub struct ArrayObject {
    /// The elements and the member surface this handle names.
    state: Rc<ArrayState>,
}

impl ArrayObject {
    /// An array with no element.
    pub fn new() -> Self {
        let state = Rc::new_cyclic(|state: &Weak<ArrayState>| {
            let members = CustomObject::new([TjsString::from(CLASS_NAME)]);
            let weak = Weak::clone(state);
            members.set_owner_provider(move || {
                weak.upgrade()
                    .map(|state| Rc::new(ArrayObject::over(state)) as Rc<dyn Dispatch>)
            });
            ArrayState {
                elements: RefCell::new(Vec::new()),
                members,
                deleted: Cell::new(0),
            }
        });
        Self { state }
    }

    /// An array in a handle, for a caller that holds one from the start.
    pub fn rc_new() -> Rc<Self> {
        Rc::new(Self::new())
    }

    /// A handle naming `state`.
    fn over(state: Rc<ArrayState>) -> Self {
        Self { state }
    }

    /// The value that names this array.
    ///
    /// A member whose answer is the receiver answers this: the same elements,
    /// the same member surface and the same object identity as the array the
    /// call reached.
    fn receiver(&self) -> Variant {
        let object: Rc<dyn Dispatch> = Rc::new(Self::over(Rc::clone(&self.state)));
        Variant::Object(Closure::bound(object))
    }

    /// The number of elements, holes included.
    pub fn len(&self) -> usize {
        self.state.elements.borrow().len()
    }

    /// Whether the array holds no element.
    pub fn is_empty(&self) -> bool {
        self.state.elements.borrow().is_empty()
    }

    /// Appends `value` and answers the position it was stored at.
    pub fn append(&self, value: Variant) -> Result<usize, ArrayError> {
        let mut elements = self.state.elements.borrow_mut();
        elements
            .try_reserve(1)
            .map_err(|_| ArrayError::AllocationFailed)?;
        elements.push(value);
        Ok(elements.len() - 1)
    }

    /// Appends `values` and answers the new count.
    pub fn push(&self, values: &[Variant]) -> Result<usize, ArrayError> {
        let index = i64::try_from(self.len()).map_err(|_| ArrayError::LengthOutOfRange)?;
        self.insert_many(index, values)?;
        Ok(self.len())
    }

    /// Appends `values` at the front and answers the new count.
    pub fn unshift(&self, values: &[Variant]) -> Result<usize, ArrayError> {
        self.insert_many(0, values)?;
        Ok(self.len())
    }

    /// Inserts `value` at `index`.
    ///
    /// A negative index counts from the end. An index below the start or past
    /// the end is [`ArrayError::IndexOutOfRange`]; an index equal to the count
    /// appends.
    pub fn insert(&self, index: i64, value: Variant) -> Result<(), ArrayError> {
        self.insert_many(index, std::slice::from_ref(&value))
    }

    /// Inserts `values` at `index`, the first value at the position.
    ///
    /// The position rules are [`ArrayObject::insert`]'s.
    pub fn insert_many(&self, index: i64, values: &[Variant]) -> Result<(), ArrayError> {
        let mut elements = self.state.elements.borrow_mut();
        let position = insert_position(index, elements.len())?;
        elements
            .try_reserve(values.len())
            .map_err(|_| ArrayError::AllocationFailed)?;
        elements.splice(position..position, values.iter().cloned());
        Ok(())
    }

    /// Removes and answers the last element, or the empty value when there is
    /// none.
    pub fn pop(&self) -> Result<Variant, ArrayError> {
        match self.state.elements.borrow_mut().pop() {
            Some(value) => Ok(value),
            None => Ok(Variant::Void),
        }
    }

    /// Removes and answers the first element, or the empty value when there is
    /// none.
    pub fn shift(&self) -> Result<Variant, ArrayError> {
        let mut elements = self.state.elements.borrow_mut();
        if elements.is_empty() {
            return Ok(Variant::Void);
        }
        Ok(elements.remove(0))
    }

    /// Removes the element at `index` and shifts the tail down.
    ///
    /// A negative index counts from the end. An index outside the array is
    /// [`ArrayError::IndexOutOfRange`].
    pub fn erase(&self, index: i64) -> Result<(), ArrayError> {
        let mut elements = self.state.elements.borrow_mut();
        let position = erase_position(index, elements.len())?;
        elements.remove(position);
        Ok(())
    }

    /// Removes the elements equal to `value` and answers how many were
    /// removed.
    ///
    /// Equality is the same-kind comparison: two numbers of different kinds
    /// are not equal, and an object is equal only to the same object with the
    /// same receiver. With `all` false only the first equal element is
    /// removed.
    pub fn remove(&self, value: &Variant, all: bool) -> Result<usize, ArrayError> {
        let mut elements = self.state.elements.borrow_mut();
        let mut removed = 0usize;
        elements.retain(|element| {
            if (all || removed == 0) && discern_compare(value, element) {
                removed += 1;
                false
            } else {
                true
            }
        });
        Ok(removed)
    }

    /// Answers the position of the first element equal to `value`, or `-1`.
    ///
    /// The comparison is [`ArrayObject::remove`]'s. `start` is the first
    /// position searched; a negative one counts from the end and is clamped to
    /// the start.
    pub fn find(&self, value: &Variant, start: i64) -> Result<i64, ArrayError> {
        let elements = self.state.elements.borrow();
        let len = elements.len();
        let length = i64::try_from(len).map_err(|_| ArrayError::LengthOutOfRange)?;
        let mut at = if start < 0 {
            start
                .checked_add(length)
                .ok_or(ArrayError::LengthOutOfRange)?
        } else {
            start
        };
        if at < 0 {
            at = 0;
        }
        if at >= length {
            return Ok(-1);
        }
        let mut position = usize::try_from(at).map_err(|_| ArrayError::IndexOutOfRange)?;
        while position < len {
            if discern_compare(value, &elements[position]) {
                return i64::try_from(position).map_err(|_| ArrayError::LengthOutOfRange);
            }
            position += 1;
        }
        Ok(-1)
    }

    /// Removes every element; the named members stay.
    pub fn clear(&self) -> Result<(), ArrayError> {
        self.state.elements.borrow_mut().clear();
        Ok(())
    }

    /// Replaces every element with a copy of `source`'s elements.
    ///
    /// The target is emptied first, so an array assigned from itself ends
    /// empty. The named members are not touched.
    pub fn assign(&self, source: &Self) -> Result<(), ArrayError> {
        self.state.elements.borrow_mut().clear();
        let values = source.snapshot();
        *self.state.elements.borrow_mut() = values;
        Ok(())
    }

    /// Splits `text` around the matches of `pattern` and replaces the
    /// elements.
    ///
    /// A text pattern is a set of boundary characters: every character it
    /// holds is a boundary, and the boundary characters are not kept. A
    /// regular-expression pattern splits at the matches the expression found,
    /// and a group the match captured does not become a field. A boundary
    /// that leaves an empty field is skipped when `purge` reads as true. The
    /// elements are cleared before the values are converted, so a conversion
    /// failure leaves the array empty.
    pub fn split(
        &self,
        pattern: &Variant,
        text: &Variant,
        purge: &Variant,
    ) -> Result<(), ArrayError> {
        self.state.elements.borrow_mut().clear();
        let text = text.to_string().map_err(conversion)?;
        let purge = truthy(purge)?;
        if let Variant::Object(closure) = pattern
            && let Some(object) = closure.object()
            && let Some(Variant::Object(entry)) =
                object.rust_member(&TjsString::from(SPLIT_INTERFACE))
            && let Some(entry) = entry.object()
        {
            let arguments = [
                Variant::String(text),
                Variant::Integer(if purge { 1 } else { 0 }),
            ];
            entry.func_call(
                &TjsString::from(SPLIT_INTERFACE),
                Some(&arguments),
                Some(self),
            )?;
            return Ok(());
        }
        let pattern = pattern.to_string().map_err(conversion)?;
        let fields = split_fields(&text, &pattern, purge);
        *self.state.elements.borrow_mut() = fields;
        Ok(())
    }

    /// Joins the elements with `delimiter` and answers the text.
    ///
    /// Every element becomes its text; with `purge_empty` the elements holding
    /// the empty value are skipped instead of contributing an empty field.
    pub fn join(&self, delimiter: &TjsString, purge_empty: bool) -> Result<TjsString, ArrayError> {
        let values = self.snapshot();
        let mut out = TjsString::new();
        let mut first = true;
        for value in &values {
            if purge_empty && matches!(value, Variant::Void) {
                continue;
            }
            if !first {
                out = out.concat(delimiter);
            }
            first = false;
            let text = value.to_string().map_err(conversion)?;
            out = out.concat(&text);
        }
        Ok(out)
    }

    /// Sorts the elements in `order`.
    ///
    /// With `stable` the elements that compare equal keep their order; without
    /// it their order is the sort's own. An element that has no order (an octet
    /// or an object) is [`ArrayError::Convert`]. The sort runs on the live
    /// elements, so a conversion that fails part way leaves the partial
    /// ordering the sort had reached.
    pub fn sort(&self, order: SortOrder, stable: bool) -> Result<(), ArrayError> {
        let mut before = |left: &Variant, right: &Variant| less(left, right, order);
        let mut elements = self.state.elements.borrow_mut();
        if stable {
            stable_sort_values(&mut elements[..], &mut before, &|| {
                ArrayError::LengthOutOfRange
            })
        } else {
            sort_values(&mut elements[..], &mut before)
        }
    }

    /// Reverses the order of the elements.
    pub fn reverse(&self) -> Result<(), ArrayError> {
        self.state.elements.borrow_mut().reverse();
        Ok(())
    }

    /// Packs the elements with `format`'s template.
    ///
    /// Answers the bytes, or the null object when the template wrote no byte
    /// at all; the format itself is the only description of what the bytes
    /// hold.
    pub fn pack(&self, format: &TjsString) -> Result<Variant, ArrayError> {
        let values = self.snapshot();
        match octet_pack::pack(format, &values)? {
            Some(octet) => Ok(Variant::Octet(octet)),
            None => Ok(Variant::Object(Closure::null())),
        }
    }

    /// Writes the elements to `name` as text, one line per element.
    ///
    /// A text, an integer and a real are written as their text; every other
    /// value writes nothing but still ends its line. The stream is opened with
    /// `mode` before anything is written, and the mode names the container the
    /// host writes around the text.
    ///
    /// # Errors
    ///
    /// [`StructError::Stream`] when the host cannot open the name or the
    /// stream fails, and [`StructError::Text`] when an element has no text.
    pub fn save(&self, name: &TjsString, mode: &TjsString) -> Result<(), StructError> {
        let mut stream = stream::open_text_write(name, mode)?;
        for index in 0..self.len() {
            let index = i64::try_from(index).map_err(|_| StructError::LengthOutOfRange)?;
            let value = self
                .prop_get_by_num(index, MemberFlags::NONE)
                .map_err(member_error)?;
            match &value {
                Variant::String(_) | Variant::Integer(_) | Variant::Real(_) => {
                    let text = value.to_string()?;
                    stream.write(&text)?;
                }
                Variant::Void | Variant::Octet(_) | Variant::Object(_) => {}
            }
            stream.write(&TjsString::from(LINE_BREAK))?;
        }
        Ok(())
    }

    /// Replaces the elements with the lines of the text `name` holds.
    ///
    /// A line ends at a carriage return, a line feed, or a carriage return and
    /// a line feed; the text after the last terminator is a line when it is not
    /// empty. Every element the text produces is a text. The stream is opened
    /// and only then is the array emptied, so a name the host cannot open
    /// leaves the elements as they were.
    ///
    /// # Errors
    ///
    /// [`StructError::Stream`] when the host cannot open the name or the
    /// stream fails, and [`StructError::InvalidObject`] when the array has
    /// been invalidated.
    pub fn load(&self, name: &TjsString, mode: &TjsString) -> Result<(), StructError> {
        let mut stream = stream::open_text_read(name, mode)?;
        self.clear().map_err(|_| StructError::InvalidObject)?;
        let text = stream.read_all()?;
        for line in split_lines(&text) {
            self.append(line)
                .map_err(|_| StructError::LengthOutOfRange)?;
        }
        Ok(())
    }

    /// The text a structured save writes for this array.
    ///
    /// The text is the array's own, without a file or a stream around it; see
    /// the dictionary module for the grammar.
    ///
    /// # Errors
    ///
    /// [`StructError::Members`] and [`StructError::InvalidObject`] when a
    /// container in the save cannot be walked, and [`StructError::Text`] when
    /// an object value has no text form.
    pub fn save_struct_text(&self) -> Result<TjsString, StructError> {
        structure_text(self, &ClassNames)
    }

    /// The binary form of this array, its signature included.
    ///
    /// # Errors
    ///
    /// [`StructError::Members`] and [`StructError::InvalidObject`] when a
    /// container in the save cannot be walked.
    pub fn save_struct_binary(&self) -> Result<Vec<u8>, StructError> {
        structure_binary(self)
    }

    /// Writes this array to `name` in the form `mode` selects: the binary form
    /// when the mode holds a `b`, and the text form otherwise.
    ///
    /// # Errors
    ///
    /// [`StructError::Stream`] when the host cannot open the name or the stream
    /// fails, and the form's own failures as [`Self::save_struct_text`] reports
    /// them.
    pub fn save_struct(&self, name: &TjsString, mode: &TjsString) -> Result<(), StructError> {
        if mode.as_utf16().contains(&u16::from(b'b')) {
            let bytes = self.save_struct_binary()?;
            let mut stream = stream::open_binary_write(name, mode)?;
            stream.write(&bytes)?;
            return Ok(());
        }
        let text = self.save_struct_text()?;
        let mut stream = stream::open_text_write(name, mode)?;
        stream.write(&text)?;
        Ok(())
    }

    /// Replaces the elements with the array `name` holds in the binary form,
    /// and answers the value the stream holds.
    ///
    /// The array is emptied before the stream is opened, so a name the host
    /// cannot open leaves it empty; the elements follow. A body whose root is a
    /// dictionary is [`StructError::InvalidArgument`]. A body whose root is a
    /// single value leaves the array as the save found it — emptied — and that
    /// value is the answer.
    ///
    /// # Errors
    ///
    /// [`StructError::Stream`] when the host cannot open the name or the
    /// stream fails, [`StructError::InvalidArgument`] when the stream is not
    /// the binary form or its root is a dictionary, [`StructError::Read`] when
    /// the body is not one the reader accepts, and [`StructError::InvalidObject`]
    /// when the array has been invalidated.
    pub fn load_struct(&self, name: &TjsString, mode: &TjsString) -> Result<Variant, StructError> {
        self.clear().map_err(|_| StructError::InvalidObject)?;
        let value = read_struct_stream(name, mode)?;
        let Variant::Object(closure) = &value else {
            return Ok(value);
        };
        let Some(object) = closure.object() else {
            return Ok(value);
        };
        match container_kind(&**object) {
            Some(Container::Array) => {
                let count = object
                    .prop_get(&TjsString::from("count"), MemberFlags::NONE, None)
                    .map_err(member_error)?;
                let count = count
                    .to_integer()
                    .map_err(|_| StructError::Members(ObjectError::CallNotServed))?;
                if count < 0 {
                    return Err(StructError::Members(ObjectError::CallNotServed));
                }
                let count = usize::try_from(count).map_err(|_| StructError::LengthOutOfRange)?;
                for index in 0..count {
                    let name = TjsString::from(index.to_string());
                    let value = object
                        .prop_get(&name, MemberFlags::NONE, None)
                        .map_err(member_error)?;
                    self.append(value)
                        .map_err(|_| StructError::LengthOutOfRange)?;
                }
                Ok(self.receiver())
            }
            Some(Container::Dictionary) => Err(StructError::InvalidArgument),
            None => Ok(value),
        }
    }

    /// Copies `source`'s elements into this array, one deep copy per element,
    /// and drops the elements it held.
    ///
    /// The array is emptied before the source is checked, so a refused source
    /// leaves it empty. The source must be an array: a dictionary, and any
    /// other object, is [`StructError::NotAContainer`], a value that is not an
    /// object raises the conversion failure, and the null object is
    /// [`StructError::NullAccess`].
    ///
    /// # Errors
    ///
    /// [`StructError::NotAContainer`], [`StructError::NullAccess`], the object
    /// conversion failure, and the copy's own failures as
    /// [`super::dictionary::copy_value`] reports them.
    pub fn assign_struct(&self, source: &Variant) -> Result<(), StructError> {
        self.clear().map_err(|_| StructError::InvalidObject)?;
        let Variant::Object(closure) = source else {
            return Err(StructError::Members(object_conversion_error(source)));
        };
        let Some(object) = closure.objthis().or_else(|| closure.object()) else {
            return Err(StructError::NullAccess);
        };
        if container_kind(&**object) != Some(Container::Array) {
            return Err(StructError::NotAContainer);
        }
        let count = object
            .prop_get(&TjsString::from("count"), MemberFlags::NONE, None)
            .map_err(member_error)?;
        let count = count
            .to_integer()
            .map_err(|_| StructError::Members(ObjectError::CallNotServed))?;
        if count < 0 {
            return Err(StructError::Members(ObjectError::CallNotServed));
        }
        let count = usize::try_from(count).map_err(|_| StructError::LengthOutOfRange)?;
        let mut stack = vec![super::dictionary::identity(&**object)];
        for index in 0..count {
            let name = TjsString::from(index.to_string());
            let value = object
                .prop_get(&name, MemberFlags::NONE, None)
                .map_err(member_error)?;
            let copied = copy_value(&value, &mut stack)?;
            self.append(copied)
                .map_err(|_| StructError::LengthOutOfRange)?;
        }
        Ok(())
    }

    /// Reads the element at `index`.
    ///
    /// A negative index counts from the end. A position past the end, in either
    /// direction, answers the empty value and does not grow the array; with
    /// [`MemberFlags::MUST_EXIST`] it is [`ObjectError::MemberNotFound`] instead.
    #[inline]
    pub fn prop_get_by_num(&self, index: i64, flags: MemberFlags) -> Result<Variant, ObjectError> {
        self.check_valid()?;
        let elements = self.state.elements.borrow();
        if index >= 0 {
            let position = usize::try_from(index).map_err(|_| ObjectError::CallNotServed)?;
            if let Some(value) = elements.get(position) {
                return Ok(value.clone());
            }
            if flags.contains(MemberFlags::MUST_EXIST) {
                return Err(ObjectError::MemberNotFound);
            }
            return Ok(Variant::Void);
        }
        let len = elements.len();
        let resolved = resolve_index(index, len).map_err(object_error)?;
        let length = i64::try_from(len).map_err(|_| ObjectError::CallNotServed)?;
        if resolved < 0 || resolved >= length {
            if flags.contains(MemberFlags::MUST_EXIST) {
                return Err(ObjectError::MemberNotFound);
            }
            return Ok(Variant::Void);
        }
        let position = usize::try_from(resolved).map_err(|_| ObjectError::CallNotServed)?;
        elements
            .get(position)
            .cloned()
            .ok_or(ObjectError::MemberNotFound)
    }

    /// Writes `value` to the element at `index`.
    ///
    /// A negative index counts from the end. A write past the end grows the
    /// array with empty values, unless [`MemberFlags::MUST_EXIST`] is set, when
    /// it is [`ObjectError::MemberNotFound`]; a negative index below the start
    /// is [`ObjectError::MemberNotFound`] as well.
    #[inline]
    pub fn prop_set_by_num(
        &self,
        index: i64,
        flags: MemberFlags,
        value: &Variant,
    ) -> Result<(), ObjectError> {
        self.check_valid()?;
        let mut elements = self.state.elements.borrow_mut();
        if index >= 0 {
            let position = usize::try_from(index).map_err(|_| ObjectError::CallNotServed)?;
            let len = elements.len();
            if position < len {
                match (&mut elements[position], value) {
                    (Variant::Integer(dst), Variant::Integer(src)) => *dst = *src,
                    (Variant::Real(dst), Variant::Real(src)) => *dst = *src,
                    (slot, _) => slot.replace(value.clone()),
                }
                return Ok(());
            }
            if flags.contains(MemberFlags::MUST_EXIST) {
                return Err(ObjectError::MemberNotFound);
            }
            if position == len {
                elements.push(value.clone());
                return Ok(());
            }
            let new_length = position.checked_add(1).ok_or(ObjectError::CallNotServed)?;
            elements.resize(new_length, Variant::Void);
            elements[position].replace(value.clone());
            return Ok(());
        }
        let len = elements.len();
        let resolved = resolve_index(index, len).map_err(object_error)?;
        if resolved < 0 {
            return Err(ObjectError::MemberNotFound);
        }
        let position = usize::try_from(resolved).map_err(|_| ObjectError::CallNotServed)?;
        if position >= len {
            if flags.contains(MemberFlags::MUST_EXIST) {
                return Err(ObjectError::MemberNotFound);
            }
            let new_length = position.checked_add(1).ok_or(ObjectError::CallNotServed)?;
            elements.resize(new_length, Variant::Void);
        }
        elements[position].replace(value.clone());
        Ok(())
    }

    /// Removes the element at `index`, shifting the tail down.
    ///
    /// A negative index counts from the end. A position outside the array is
    /// [`ObjectError::MemberNotFound`].
    pub fn delete_member_by_num(&self, index: i64) -> Result<(), ObjectError> {
        self.check_valid()?;
        let len = self.len();
        let resolved = resolve_index(index, len).map_err(object_error)?;
        let length = i64::try_from(len).map_err(|_| ObjectError::CallNotServed)?;
        if resolved < 0 || resolved >= length {
            return Err(ObjectError::MemberNotFound);
        }
        let position = usize::try_from(resolved).map_err(|_| ObjectError::CallNotServed)?;
        let mut elements = self.state.elements.borrow_mut();
        if position >= elements.len() {
            return Err(ObjectError::MemberNotFound);
        }
        elements.remove(position);
        Ok(())
    }

    /// The class member `name` names when this instance still holds it.
    ///
    /// Deleting a class member removes this instance's copy, so a deleted
    /// name resolves to no member until a write installs an ordinary own
    /// member under it.
    fn live_member(&self, name: &TjsString) -> Option<ArrayMember> {
        let member = ArrayMember::lookup(name)?;
        (!self.class_member_deleted(member)).then_some(member)
    }

    /// Whether this instance has had the class member `member` deleted.
    fn class_member_deleted(&self, member: ArrayMember) -> bool {
        self.state.deleted.get() & member.bit() != 0
    }

    /// Records that this instance no longer holds the class member `member`.
    fn delete_class_member(&self, member: ArrayMember) {
        self.state
            .deleted
            .set(self.state.deleted.get() | member.bit());
    }

    /// The failure an invalidated array answers with.
    fn check_valid(&self) -> Result<(), ObjectError> {
        if self.state.members.is_valid() {
            Ok(())
        } else {
            Err(ObjectError::InvalidObject)
        }
    }

    /// The failure an invalidated array answers to an operation.
    fn check(&self) -> Result<(), ArrayError> {
        if self.state.members.is_valid() {
            Ok(())
        } else {
            Err(ArrayError::InvalidObject)
        }
    }

    /// The elements, cloned out so that no borrow covers a callback.
    fn snapshot(&self) -> Vec<Variant> {
        self.state.elements.borrow().clone()
    }

    /// Sets the number of elements, filling a grown tail with empty values.
    fn resize(&self, length: usize) -> Result<(), ArrayError> {
        let mut elements = self.state.elements.borrow_mut();
        if length <= elements.len() {
            elements.truncate(length);
            return Ok(());
        }
        let additional = length - elements.len();
        elements
            .try_reserve(additional)
            .map_err(|_| ArrayError::AllocationFailed)?;
        elements.resize(length, Variant::Void);
        Ok(())
    }

    /// Sets the count from the value a write to `count` or `length` holds.
    fn set_length(&self, length: &Variant) -> Result<(), ArrayError> {
        self.check()?;
        let length = length.to_integer().map_err(conversion)?;
        let length = (length as u32) as usize;
        self.resize(length)
    }
}

impl Default for ArrayObject {
    fn default() -> Self {
        Self::new()
    }
}

/// The raw `count` member an address-of read publishes.
///
/// A read that ignores properties answers this object rather than the count,
/// so a dereference can reach the array's own getter through the receiver it
/// was bound to.
struct CountProperty;

/// The name the count property reads and writes.
const COUNT_NAME: &str = "count";

impl Dispatch for CountProperty {
    fn object_id(&self) -> Option<u64> {
        None
    }

    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let receiver = objthis.ok_or(ObjectError::InvalidObject)?;
        receiver.prop_get(name, flags, Some(receiver))
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        let receiver = objthis.ok_or(ObjectError::InvalidObject)?;
        receiver.prop_set(name, flags, value, Some(receiver))
    }

    fn delete_member(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        let receiver = objthis.ok_or(ObjectError::InvalidObject)?;
        receiver.delete_member(name, flags, Some(receiver))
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
        class: &TjsString,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        Ok(class.eq_str("Object"))
    }

    fn class_names(&self) -> Vec<TjsString> {
        Vec::new()
    }

    fn add_class_name(&self, _name: &TjsString) -> Result<(), ObjectError> {
        Err(ObjectError::CallNotServed)
    }

    fn is_valid(&self) -> bool {
        true
    }

    fn invalidate(&self) -> bool {
        false
    }

    fn prop_get_default(&self, objthis: Option<&dyn Dispatch>) -> Result<Variant, ObjectError> {
        self.prop_get(&TjsString::from(COUNT_NAME), MemberFlags::NONE, objthis)
    }

    fn prop_set_default(
        &self,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.prop_set(
            &TjsString::from(COUNT_NAME),
            MemberFlags::NONE,
            value,
            objthis,
        )
    }
}

/// A native array member read as a value, callable on the array it came from.
///
/// The value keeps the state it was read from, so the array stays alive while
/// a caller holds the method.
struct ArrayMethod {
    /// The operation the value runs.
    member: ArrayMember,
    /// The elements and the member surface the value was read from.
    state: Rc<ArrayState>,
}

impl Dispatch for ArrayMethod {
    fn object_id(&self) -> Option<u64> {
        None
    }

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
        class: &TjsString,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        Ok(class.eq_str("Object") || class.eq_str("Function"))
    }

    fn class_names(&self) -> Vec<TjsString> {
        Vec::new()
    }

    fn add_class_name(&self, _name: &TjsString) -> Result<(), ObjectError> {
        Err(ObjectError::CallNotServed)
    }

    fn is_valid(&self) -> bool {
        true
    }

    fn invalidate(&self) -> bool {
        false
    }

    fn func_member(
        &self,
        name: &TjsString,
        _objthis: Option<&dyn Dispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        if name.is_empty() {
            Some(Ok(Variant::String(TjsString::from(self.member.name()))))
        } else {
            None
        }
    }

    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        if !name.is_empty() {
            return Err(ObjectError::CallNotServed);
        }
        let array = ArrayObject::over(Rc::clone(&self.state));
        self.member.call(&array, argv.unwrap_or(&[]))
    }
}

/// A live count member read and written through its array.
struct ArrayCountProperty {
    /// The elements and the member surface the property belongs to.
    state: Rc<ArrayState>,
}

impl PropertyCall for ArrayCountProperty {
    fn call(
        &self,
        value: Option<&Variant>,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        let array = ArrayObject::over(Rc::clone(&self.state));
        match value {
            None => i64::try_from(array.len())
                .map(Variant::from)
                .map_err(|_| ObjectError::CallNotServed),
            Some(value) => {
                array.set_length(value).map_err(object_error)?;
                Ok(Variant::Void)
            }
        }
    }
}

impl Dispatch for ArrayObject {
    fn property_pair(
        &self,
        name: &TjsString,
    ) -> Option<(Rc<dyn PropertyCall>, Rc<dyn PropertyCall>)> {
        match self.live_member(name) {
            Some(ArrayMember::Count | ArrayMember::Length) => {
                let call: Rc<dyn PropertyCall> = Rc::new(ArrayCountProperty {
                    state: Rc::clone(&self.state),
                });
                Some((Rc::clone(&call), call))
            }
            _ => None,
        }
    }

    fn object_id(&self) -> Option<u64> {
        self.state.members.object_id()
    }

    fn mirror_generation(&self) -> Option<u64> {
        self.state.members.mirror_generation()
    }

    fn mirror_changes(
        &self,
        generation: u64,
    ) -> Result<Option<(u64, Vec<(TjsString, Variant)>)>, ObjectError> {
        self.state.members.mirror_changes(generation)
    }

    fn prop_get(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.check_valid()?;
        if let Some(index) = script_index(name).map_err(object_error)? {
            return self.prop_get_by_num(index, flags);
        }
        // The instance's named member is looked up before the class member, the
        // way a write to a class member's name installs the write on the
        // instance.
        match self
            .state
            .members
            .read_own(name, MemberFlags::IGNORE_PROPERTY, objthis, None)
        {
            Ok(Some(_)) => return self.state.members.prop_get(name, flags, objthis),
            Ok(None) => {}
            Err(error) => return Err(error),
        }
        match self.live_member(name) {
            Some(ArrayMember::Count | ArrayMember::Length) => {
                if flags.contains(MemberFlags::IGNORE_PROPERTY) {
                    // An address-of read answers the raw property, whose
                    // default member asks the bound receiver for the count.
                    return Ok(Variant::Object(Closure::new(Rc::new(CountProperty))));
                }
                let length = i64::try_from(self.len()).map_err(|_| ObjectError::CallNotServed)?;
                Ok(Variant::from(length))
            }
            // A native member read as a value is callable on the array it was
            // read from; a named call still reaches the operation directly.
            Some(member) => {
                let method: Rc<dyn Dispatch> = Rc::new(ArrayMethod {
                    member,
                    state: Rc::clone(&self.state),
                });
                let receiver: Rc<dyn Dispatch> = Rc::new(ArrayObject::over(Rc::clone(&self.state)));
                Ok(Variant::Object(Closure::with(Some(method), Some(receiver))))
            }
            None => self.state.members.prop_get(name, flags, objthis),
        }
    }

    fn prop_set(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        value: &Variant,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.check_valid()?;
        if let Some(index) = script_index(name).map_err(object_error)? {
            return self.prop_set_by_num(index, flags, value);
        }
        match self
            .state
            .members
            .read_own(name, MemberFlags::IGNORE_PROPERTY, objthis, None)
        {
            Ok(Some(_)) => return self.state.members.prop_set(name, flags, value, objthis),
            Ok(None) => {}
            Err(error) => return Err(error),
        }
        match self.live_member(name) {
            Some(ArrayMember::Count | ArrayMember::Length)
                if !flags.contains(MemberFlags::IGNORE_PROPERTY) =>
            {
                self.set_length(value).map_err(object_error)
            }
            // A write to a class member installs the value on this instance,
            // where it stands in front of the class's member from then on.
            Some(_) => {
                let flags = MemberFlags::from_bits(
                    (flags.bits() & !MemberFlags::MUST_EXIST.bits()) | MemberFlags::ENSURE.bits(),
                );
                self.state.members.prop_set(name, flags, value, objthis)
            }
            None => self.state.members.prop_set(name, flags, value, objthis),
        }
    }

    fn delete_member(
        &self,
        name: &TjsString,
        flags: MemberFlags,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        self.check_valid()?;
        if let Some(index) = script_index(name).map_err(object_error)? {
            return self.delete_member_by_num(index);
        }
        let class_member = ArrayMember::lookup(name);
        match self.state.members.delete_member(name, flags, objthis) {
            Ok(()) => {
                // An own member written over a class member's name replaces the
                // instance's copy; deleting it removes the name entirely.
                if let Some(member) = class_member {
                    self.delete_class_member(member);
                }
                Ok(())
            }
            // A class member the instance still holds is its own copy at
            // construction; deleting it removes that copy, not the class's
            // table.
            Err(ObjectError::MemberNotFound) => match class_member {
                Some(member) if !self.class_member_deleted(member) => {
                    self.delete_class_member(member);
                    Ok(())
                }
                _ => Err(ObjectError::MemberNotFound),
            },
            Err(error) => Err(error),
        }
    }

    fn enum_members(
        &self,
        _flags: MemberFlags,
        _callback: &mut dyn FnMut(&TjsString, u32, &Variant) -> bool,
    ) -> Result<(), ObjectError> {
        // The array's native surface does not implement member enumeration,
        // so the walk visits no member.
        Ok(())
    }

    fn is_instance_of(
        &self,
        class: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<bool, ObjectError> {
        self.state.members.is_instance_of(class, objthis)
    }

    fn class_names(&self) -> Vec<TjsString> {
        self.state.members.class_names()
    }

    fn add_class_name(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.state.members.add_class_name(name)
    }

    fn text_type(&self) -> Option<TjsString> {
        self.state.members.text_type()
    }

    fn set_object_type(&self, text: Option<TjsString>) -> Result<(), ObjectError> {
        self.state.members.set_object_type(text)
    }

    fn set_class_display(&self, name: &TjsString) -> Result<(), ObjectError> {
        self.state.members.set_class_display(name)
    }

    fn set_call_missing(&self) -> Result<(), ObjectError> {
        self.state.members.set_call_missing()
    }

    fn is_valid(&self) -> bool {
        self.state.members.is_valid()
    }

    fn invalidate(&self) -> bool {
        if !self.state.members.invalidate() {
            return false;
        }
        self.state.elements.borrow_mut().clear();
        true
    }

    fn dense_items(&self) -> Option<Vec<Variant>> {
        Some(self.snapshot())
    }

    fn func_member(
        &self,
        name: &TjsString,
        objthis: Option<&dyn Dispatch>,
    ) -> Option<Result<Variant, ObjectError>> {
        let stored = self.state.members.func_member(name, objthis);
        if !matches!(&stored, Some(Err(ObjectError::MemberNotFound))) {
            return stored;
        }
        match self.live_member(name) {
            Some(ArrayMember::Count | ArrayMember::Length) => {
                Some(Err(ObjectError::NotImplemented))
            }
            Some(_) => None,
            None => stored,
        }
    }

    fn func_call(
        &self,
        name: &TjsString,
        argv: Option<&[Variant]>,
        objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        self.check_valid()?;
        let arguments = argv.unwrap_or(&[]);
        match self.live_member(name) {
            Some(member) => {
                let answer = member.call(self, arguments)?;
                if objthis.is_none()
                    && matches!(
                        member,
                        ArrayMember::Load
                            | ArrayMember::LoadStruct
                            | ArrayMember::Save
                            | ArrayMember::SaveStruct
                    )
                {
                    Ok(Variant::Void)
                } else {
                    Ok(answer)
                }
            }
            None => self.state.members.func_call(name, argv, objthis),
        }
    }

    /// Reads the element a number subscript names.
    ///
    /// The index space answers directly: the position is resolved against the
    /// sequence, with no member name built and no member map walked, so a
    /// subscript costs a bounds check. `objthis` is the array's own surface
    /// and takes no receiver.
    fn prop_get_by_num(
        &self,
        index: i64,
        flags: MemberFlags,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<Variant, ObjectError> {
        ArrayObject::prop_get_by_num(self, index, flags)
    }

    /// Writes the element a number subscript names.
    ///
    /// The write resolves the position against the sequence and stores there,
    /// with no member name built and no member map walked. A write with the
    /// ensuring flag, or past the end, grows the sequence.
    fn prop_set_by_num(
        &self,
        index: i64,
        flags: MemberFlags,
        value: &Variant,
        _objthis: Option<&dyn Dispatch>,
    ) -> Result<(), ObjectError> {
        ArrayObject::prop_set_by_num(self, index, flags, value)
    }
}

/// Maps an array operation's failure onto the dispatch surface.
///
/// The operation's own range, conversion and pack messages travel as the
/// engine's refusal; the dispatch's own member errors keep their identity.
/// Both range failures name the one message the engine raises for a value
/// outside the range an operation accepts.
pub(crate) fn object_error(error: ArrayError) -> ObjectError {
    match error {
        ArrayError::InvalidObject => ObjectError::InvalidObject,
        ArrayError::IndexOutOfRange | ArrayError::LengthOutOfRange => {
            ObjectError::Engine(TjsString::from("The value is out of the range"))
        }
        ArrayError::AllocationFailed => ObjectError::Engine(TjsString::from("std::bad_alloc")),
        ArrayError::Convert { message, .. } => ObjectError::Engine(message),
        ArrayError::Pack(error) => pack_error(error),
        ArrayError::Dispatch(error) => error,
    }
}

/// The refusal a member answers for a parameter its rule cannot use.
///
/// The wording is the text the raise for this failure carries, read from the
/// message table now so a reassigned message reaches the script: a byte
/// string's unpack refuses a template that is not a text the same way.
fn invalid_parameter() -> ObjectError {
    let unwind = Unwind::raised(Raise::InvalidParameter);
    ObjectError::Engine(TjsString::from(throw::message_of(&unwind)))
}

/// The message a pack format's own refusal raises.
fn pack_error(error: PackError) -> ObjectError {
    match error {
        PackError::UnknownTemplate => {
            ObjectError::Engine(TjsString::from("Unknown pack/unpack TEMPLATE charcter"))
        }
        PackError::BitString => ObjectError::Engine(TjsString::from("Unknown bit string charcter")),
        PackError::HexString => ObjectError::Engine(TjsString::from("Unknown Hex string charcter")),
        PackError::LengthOutOfRange => {
            ObjectError::Engine(TjsString::from("The value is out of the range"))
        }
        PackError::Value(_)
        | PackError::OutputUnderflow
        | PackError::Unsupported
        | PackError::Text
        | PackError::Base64
        | PackError::NoProgress => ObjectError::CallNotServed,
    }
}

/// The array failure a refused conversion is.
///
/// The message quotes the operand the conversion refused, which the error
/// carries, and the kind it was refused for.
fn conversion(error: VariantError) -> ArrayError {
    let message = match &error {
        VariantError::Convert { to, value } => {
            TjsString::from(conversion_message(&value.to_string(), to))
        }
        VariantError::IntegerOutOfRange => TjsString::from("The integer result is out of range"),
        VariantError::DivideByZero => TjsString::from("Division by zero"),
    };
    ArrayError::Convert { error, message }
}

/// The integer a call's argument is read as.
fn integer_argument(value: &Variant) -> Result<i64, ObjectError> {
    value
        .to_integer()
        .map_err(|error| object_error(conversion(error)))
}

/// The 32-bit integer a call's position argument is read as.
fn integer32_argument(value: &Variant) -> Result<i32, ObjectError> {
    let integer = integer_argument(value)?;
    Ok(integer as i32)
}

/// The text a call's name or mode argument is read as.
///
/// An argument that is not given, or that holds the empty value, is the empty
/// text; every value that has a text form is that text, which is how a number
/// can name a file. A byte string has no text form, and neither does a value
/// the language refuses to convert.
fn text_argument(value: Option<&Variant>) -> Result<TjsString, ObjectError> {
    match value {
        None | Some(Variant::Void) => Ok(TjsString::new()),
        Some(value) => value
            .to_string()
            .map_err(|error| object_error(conversion(error))),
    }
}

/// The lines of a text, as a text save reads them back.
///
/// A line ends at a carriage return, a line feed, or a carriage return and a
/// line feed; the text after the last terminator is a line when it is not
/// empty, and a text that holds nothing produces no line at all.
fn split_lines(text: &TjsString) -> Vec<Variant> {
    let units = text.as_utf16();
    let carriage_return = u16::from(b'\r');
    let line_feed = u16::from(b'\n');
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    while index < units.len() {
        let unit = units[index];
        if unit != carriage_return && unit != line_feed {
            index += 1;
            continue;
        }
        lines.push(Variant::String(TjsString::from(&units[start..index])));
        index += 1;
        if unit == carriage_return && index < units.len() && units[index] == line_feed {
            index += 1;
        }
        start = index;
    }
    if start < units.len() {
        lines.push(Variant::String(TjsString::from(&units[start..])));
    }
    lines
}

/// The elements of an array, in index order.
///
/// A surface that owns a dense sequence answers its items even when the
/// sequence is invalid or its `count` member was deleted. Any other surface
/// is read one position at a time until a position is absent.
pub(crate) fn array_elements(object: &dyn Dispatch) -> Result<Vec<Variant>, ObjectError> {
    if let Some(elements) = object.dense_items() {
        return Ok(elements);
    }
    let mut elements = Vec::new();
    let mut index = 0i64;
    loop {
        match object.prop_get_by_num(index, MemberFlags::MUST_EXIST, None) {
            Ok(value) => elements.push(value),
            Err(ObjectError::MemberNotFound) => return Ok(elements),
            Err(error) => return Err(error),
        }
        index = index.checked_add(1).ok_or(ObjectError::CallNotServed)?;
    }
}

/// Replaces `array`'s elements with `source`'s, the way the `assign` member
/// does.
///
/// An array contributes its items, and any other object contributes its
/// non-hidden members as name and value pairs. The target is cleared before the
/// source is converted or read, so a refused source and an array assigned from
/// itself both leave it empty. An invalidated non-array source is ignored
/// after the clear, leaving the target empty.
fn assign_from(array: &ArrayObject, source: &Variant) -> Result<(), ObjectError> {
    array.clear().map_err(object_error)?;
    let Variant::Object(closure) = source else {
        return Err(object_conversion_error(source));
    };
    let Some(object) = closure.objthis().or_else(|| closure.object()) else {
        return Err(StructError::NullAccess.into_dispatch_error());
    };
    let array_class = TjsString::from(CLASS_NAME);
    if object.class_names().iter().any(|name| name == &array_class) {
        let elements = array_elements(&**object)?;
        for value in elements {
            array.append(value).map_err(object_error)?;
        }
        return Ok(());
    }
    let mut failure = None;
    let walked = object.enum_members(MemberFlags::IGNORE_PROPERTY, &mut |name, flags, value| {
        if flags & MemberFlags::HIDDEN.bits() != 0 {
            return true;
        }
        let pushed = (|| -> Result<(), ObjectError> {
            array
                .append(Variant::String(name.clone()))
                .map_err(object_error)?;
            array.append(value.clone()).map_err(object_error)?;
            Ok(())
        })();
        match pushed {
            Ok(()) => true,
            Err(error) => {
                failure = Some(error);
                false
            }
        }
    });
    match walked {
        Ok(()) | Err(ObjectError::InvalidObject) => {}
        Err(error) => return Err(error),
    }
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(())
}

/// The boolean a purge flag's value reads as.
fn truthy(value: &Variant) -> Result<bool, ArrayError> {
    match value {
        Variant::Void => Ok(false),
        Variant::Integer(value) => Ok(*value != 0),
        Variant::Real(value) => Ok(*value != 0.0),
        Variant::String(_) => Ok(value.to_integer().map_err(conversion)? != 0),
        Variant::Octet(value) => Ok(!value.is_empty()),
        Variant::Object(value) => Ok(!value.is_null()),
    }
}

/// The fields a text splits into around the characters of a pattern.
fn split_fields(text: &TjsString, pattern: &TjsString, purge: bool) -> Vec<Variant> {
    let units = text.as_utf16();
    let pattern = pattern.as_utf16();
    let mut fields = Vec::new();
    let mut start = 0usize;
    for (index, unit) in units.iter().enumerate() {
        if pattern.contains(unit) {
            if !purge || index > start {
                fields.push(Variant::from(TjsString::from(&units[start..index])));
            }
            start = index + 1;
        }
    }
    if !purge || units.len() > start {
        fields.push(Variant::from(TjsString::from(&units[start..])));
    }
    fields
}

/// The index a negative position resolves to, counting from the end.
fn resolve_index(index: i64, len: usize) -> Result<i64, ArrayError> {
    if index >= 0 {
        return Ok(index);
    }
    let length = i64::try_from(len).map_err(|_| ArrayError::LengthOutOfRange)?;
    index
        .checked_add(length)
        .ok_or(ArrayError::LengthOutOfRange)
}

/// The position an insert accepts: a negative index counts from the end, and
/// the count itself appends.
fn insert_position(index: i64, len: usize) -> Result<usize, ArrayError> {
    let resolved = resolve_index(index, len)?;
    if resolved < 0 {
        return Err(ArrayError::IndexOutOfRange);
    }
    let position = usize::try_from(resolved).map_err(|_| ArrayError::IndexOutOfRange)?;
    if position > len {
        return Err(ArrayError::IndexOutOfRange);
    }
    Ok(position)
}

/// The position an erase accepts: a negative index counts from the end, and
/// the count itself is out of range.
fn erase_position(index: i64, len: usize) -> Result<usize, ArrayError> {
    let resolved = resolve_index(index, len)?;
    if resolved < 0 {
        return Err(ArrayError::IndexOutOfRange);
    }
    let position = usize::try_from(resolved).map_err(|_| ArrayError::IndexOutOfRange)?;
    if position >= len {
        return Err(ArrayError::IndexOutOfRange);
    }
    Ok(position)
}

/// The index a member name denotes, when the name is an index name.
///
/// The shape is the class's: spaces, an optional sign, spaces, a digit, then
/// digits and periods, then spaces, and nothing else. The index is the integer
/// the digits before the first period read as, with the sign applied. A name
/// that is not an index is `None`; digits that do not fit a 64-bit integer are
/// [`ArrayError::IndexOutOfRange`].
fn script_index(name: &TjsString) -> Result<Option<i64>, ArrayError> {
    let units = name.as_utf16();
    let mut at = 0;
    while at < units.len() && is_space(units[at]) {
        at += 1;
    }
    if at == units.len() {
        return Ok(None);
    }
    let negative = match units[at] {
        unit if unit == u16::from(b'-') => {
            at += 1;
            true
        }
        unit if unit == u16::from(b'+') => {
            at += 1;
            false
        }
        _ => false,
    };
    while at < units.len() && is_space(units[at]) {
        at += 1;
    }
    if at == units.len() || !is_digit(units[at]) {
        return Ok(None);
    }
    let digits = at;
    while at < units.len() && (is_digit(units[at]) || units[at] == u16::from(b'.')) {
        at += 1;
    }
    while at < units.len() && is_space(units[at]) {
        at += 1;
    }
    if at != units.len() {
        return Ok(None);
    }
    let mut value = 0i64;
    let mut at = digits;
    while at < units.len() && is_digit(units[at]) {
        let digit = i64::from(units[at] - u16::from(b'0'));
        value = value
            .checked_mul(10)
            .and_then(|value| value.checked_add(digit))
            .ok_or(ArrayError::IndexOutOfRange)?;
        at += 1;
    }
    if negative {
        value = value.checked_neg().ok_or(ArrayError::IndexOutOfRange)?;
    }
    Ok(Some(value))
}

/// Whether the code unit is one the name rule skips.
fn is_space(unit: u16) -> bool {
    matches!(unit, 0x20 | 0x09 | 0x0a | 0x0b | 0x0c | 0x0d)
}

/// Whether the code unit is an ASCII digit.
fn is_digit(unit: u16) -> bool {
    unit >= u16::from(b'0') && unit <= u16::from(b'9')
}

/// The same-kind equality `find` and `remove` use.
fn discern_compare(left: &Variant, right: &Variant) -> bool {
    match (left, right) {
        (Variant::Void, Variant::Void) => true,
        (Variant::Integer(left), Variant::Integer(right)) => left == right,
        (Variant::Real(left), Variant::Real(right)) => left == right,
        (Variant::String(left), Variant::String(right)) => left == right,
        (Variant::Octet(left), Variant::Octet(right)) => left == right,
        (Variant::Object(left), Variant::Object(right)) => left.same(right),
        _ => false,
    }
}

/// Whether `left` sorts before `right` in `order`.
fn less(left: &Variant, right: &Variant, order: SortOrder) -> Result<bool, ArrayError> {
    match order {
        SortOrder::Ascending => Ok(compare_values(left, right)? == Some(Ordering::Less)),
        SortOrder::Descending => Ok(compare_values(left, right)? == Some(Ordering::Greater)),
        SortOrder::NumericAscending => {
            if both_text(left, right) {
                Ok(number_less(
                    left.to_number().map_err(conversion)?,
                    right.to_number().map_err(conversion)?,
                ))
            } else {
                Ok(compare_values(left, right)? == Some(Ordering::Less))
            }
        }
        SortOrder::NumericDescending => {
            if both_text(left, right) {
                Ok(number_less(
                    right.to_number().map_err(conversion)?,
                    left.to_number().map_err(conversion)?,
                ))
            } else {
                Ok(compare_values(left, right)? == Some(Ordering::Greater))
            }
        }
        SortOrder::TextAscending => {
            let left = left.to_string().map_err(conversion)?;
            let right = right.to_string().map_err(conversion)?;
            Ok(left.cmp(&right) == Ordering::Less)
        }
        SortOrder::TextDescending => {
            let left = left.to_string().map_err(conversion)?;
            let right = right.to_string().map_err(conversion)?;
            Ok(left.cmp(&right) == Ordering::Greater)
        }
    }
}

/// The order of two values.
fn compare_values(left: &Variant, right: &Variant) -> Result<Option<Ordering>, ArrayError> {
    left.compare(right).map_err(conversion)
}

/// Whether both values are texts.
fn both_text(left: &Variant, right: &Variant) -> bool {
    matches!(left, Variant::String(_)) && matches!(right, Variant::String(_))
}

/// The order of two numbers: integers compare exactly, every other pair as
/// reals.
fn number_less(left: Number, right: Number) -> bool {
    match (left, right) {
        (Number::Integer(left), Number::Integer(right)) => left < right,
        (left, right) => left.to_real() < right.to_real(),
    }
}

// ---------------------------------------------------------------------------
// the sorts an array runs
// ---------------------------------------------------------------------------
//
// A comparator is code, and its answers may contradict each other: the same
// pair may be reported both ways, or a chain of pairs may form a cycle. Which
// element then lands in which position is the permutation the algorithm leaves,
// and a script reads that permutation back, so the algorithms are fixed here:
//
// * the unstable call runs an introsort: a quicksort around a median-of-three
//   pivot, insertion sort for a short range, and a heap sort once the recursion
//   depth runs out;
// * the stable call sorts into a scratch buffer: each half is ordered, then the
//   two halves are merged, taking the first half's element when neither goes
//   before the other.

/// A comparison a sort orders two elements by: it answers whether its first
/// element goes before its second, and the failure the comparison may leave.
type Before<'a, E> = dyn FnMut(&Variant, &Variant) -> Result<bool, E> + 'a;

/// A range of positions in the elements a sort orders.
#[derive(Clone, Copy)]
struct Span {
    /// The first position.
    start: usize,
    /// The position after the last.
    end: usize,
}

impl Span {
    /// The range that starts at `start` and ends at `end`.
    fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }
}

/// The element at `position`.
///
/// Every scan that walks down stops at the first element, so a position is
/// never below it.
#[inline(always)]
fn element(values: &[Variant], position: usize) -> &Variant {
    &values[position]
}

/// The depth an introsort may recurse to before it sorts the range as a heap:
/// twice the width of the range in bits.
fn depth_limit(len: usize) -> usize {
    // floor(log2(len)) is the index of the widest set bit, and the sort may
    // recurse twice as deep as that
    let bits = usize::BITS - 1 - len.leading_zeros();
    2 * (bits as usize)
}

/// Sorts `values` the way an unstable sort does.
fn sort_values<E>(values: &mut [Variant], before: &mut Before<'_, E>) -> Result<(), E> {
    let len = values.len();
    if len == 0 {
        return Ok(());
    }
    introsort(values, 0, len, before, depth_limit(len), true)
}

/// Sorts the range `first..last` as an introsort.
///
/// `depth` is how many more partitions may be taken before the range is sorted
/// as a heap, and `leftmost` says whether the range starts the whole array: a
/// range that does not may be scanned one element below its first, because the
/// element there is the one the range was partitioned around.
fn introsort<E>(
    values: &mut [Variant],
    mut first: usize,
    mut last: usize,
    before: &mut Before<'_, E>,
    mut depth: usize,
    mut leftmost: bool,
) -> Result<(), E> {
    loop {
        let len = last - first;
        match len {
            0 | 1 => return Ok(()),
            2 => {
                last -= 1;
                if before(element(values, last), element(values, first))? {
                    values.swap(first, last);
                }
                return Ok(());
            }
            3 => {
                last -= 1;
                sort_three(values, first, first + 1, last, before)?;
                return Ok(());
            }
            4 => {
                last -= 1;
                sort_four(values, first, first + 1, first + 2, last, before)?;
                return Ok(());
            }
            5 => {
                last -= 1;
                sort_five(values, first, first + 1, first + 2, first + 3, last, before)?;
                return Ok(());
            }
            _ => {}
        }
        // a range shorter than this is ordered by insertion
        if len < 24 {
            if leftmost {
                insertion_sort(values, first, last, before)?;
            } else {
                insertion_sort_unguarded(values, first, last, before)?;
            }
            return Ok(());
        }
        if depth == 0 {
            heap_sort(values, first, last, before)?;
            return Ok(());
        }
        depth -= 1;
        // the middle element becomes the pivot; a long range takes the median
        // of nine of its elements instead of three
        let half = len / 2;
        if len > 128 {
            sort_three(values, first, first + half, last - 1, before)?;
            sort_three(values, first + 1, first + (half - 1), last - 2, before)?;
            sort_three(values, first + 2, first + (half + 1), last - 3, before)?;
            sort_three(
                values,
                first + (half - 1),
                first + half,
                first + (half + 1),
                before,
            )?;
            values.swap(first, first + half);
        } else {
            sort_three(values, first + half, first, last - 1, before)?;
        }
        // a range that does not start the array, whose pivot is not below the
        // element before it, puts the elements equal to the pivot on its left
        // and leaves that side already sorted
        if !leftmost && first > 0 && !before(element(values, first - 1), element(values, first))? {
            first = partition_with_equals_on_left(values, first, last, before)?;
            continue;
        }
        let (pivot, partitioned) = partition_with_equals_on_right(values, first, last, before)?;
        // a range that was already partitioned is often only a few steps from
        // sorted, and then two insertions finish the whole range
        if partitioned {
            let left_done = insertion_sort_incomplete(values, first, pivot, before)?;
            if insertion_sort_incomplete(values, pivot + 1, last, before)? {
                if left_done {
                    return Ok(());
                }
                last = pivot;
                continue;
            }
            if left_done {
                first = pivot + 1;
                continue;
            }
        }
        introsort(values, first, pivot, before, depth, leftmost)?;
        leftmost = false;
        first = pivot + 1;
    }
}

/// Orders three elements: `x` before `y` before `z` when the comparison allows.
fn sort_three<E>(
    values: &mut [Variant],
    x: usize,
    y: usize,
    z: usize,
    before: &mut Before<'_, E>,
) -> Result<bool, E> {
    if !before(element(values, y), element(values, x))? {
        if !before(element(values, z), element(values, y))? {
            return Ok(false);
        }
        values.swap(y, z);
        if before(element(values, y), element(values, x))? {
            values.swap(x, y);
        }
        return Ok(true);
    }
    if before(element(values, z), element(values, y))? {
        values.swap(x, z);
        return Ok(true);
    }
    values.swap(x, y);
    if before(element(values, z), element(values, y))? {
        values.swap(y, z);
    }
    Ok(true)
}

/// Orders four elements, given that the first three are ordered.
fn sort_four<E>(
    values: &mut [Variant],
    x1: usize,
    x2: usize,
    x3: usize,
    x4: usize,
    before: &mut Before<'_, E>,
) -> Result<(), E> {
    sort_three(values, x1, x2, x3, before)?;
    if before(element(values, x4), element(values, x3))? {
        values.swap(x3, x4);
        if before(element(values, x3), element(values, x2))? {
            values.swap(x2, x3);
            if before(element(values, x2), element(values, x1))? {
                values.swap(x1, x2);
            }
        }
    }
    Ok(())
}

/// Orders five elements, given that the first four are ordered.
fn sort_five<E>(
    values: &mut [Variant],
    x1: usize,
    x2: usize,
    x3: usize,
    x4: usize,
    x5: usize,
    before: &mut Before<'_, E>,
) -> Result<(), E> {
    sort_four(values, x1, x2, x3, x4, before)?;
    if before(element(values, x5), element(values, x4))? {
        values.swap(x4, x5);
        if before(element(values, x4), element(values, x3))? {
            values.swap(x3, x4);
            if before(element(values, x3), element(values, x2))? {
                values.swap(x2, x3);
                if before(element(values, x2), element(values, x1))? {
                    values.swap(x1, x2);
                }
            }
        }
    }
    Ok(())
}

/// Orders `first..last` by insertion, scanning down from each element.
///
/// The scan stops at the first element of the range.
fn insertion_sort<E>(
    values: &mut [Variant],
    first: usize,
    last: usize,
    before: &mut Before<'_, E>,
) -> Result<(), E> {
    let mut current = first + 1;
    while current != last {
        let previous = current - 1;
        if before(element(values, current), element(values, previous))? {
            let value = values[current].clone();
            let mut hole = current;
            let mut scan = previous;
            loop {
                values[hole] = values[scan].clone();
                hole = scan;
                if hole == first {
                    break;
                }
                scan -= 1;
                if !before(&value, element(values, scan))? {
                    break;
                }
            }
            values[hole] = value;
        }
        current += 1;
    }
    Ok(())
}

/// Orders `first..last` by insertion, given that the element before `first` is
/// no greater than any of them.
fn insertion_sort_unguarded<E>(
    values: &mut [Variant],
    first: usize,
    last: usize,
    before: &mut Before<'_, E>,
) -> Result<(), E> {
    let mut current = first + 1;
    while current != last {
        let previous = current - 1;
        if before(element(values, current), element(values, previous))? {
            let value = values[current].clone();
            let mut hole = current;
            let mut scan = previous;
            loop {
                values[hole] = values[scan].clone();
                hole = scan;
                // the element before the range is the guard; a scan that walks
                // past it stops at the first element of the array
                if hole == 0 {
                    break;
                }
                scan -= 1;
                if !before(&value, element(values, scan))? {
                    break;
                }
            }
            values[hole] = value;
        }
        current += 1;
    }
    Ok(())
}

/// Orders a short range by insertion, and answers whether it was ordered
/// outright: a range that needed many insertions is not almost sorted.
fn insertion_sort_incomplete<E>(
    values: &mut [Variant],
    first: usize,
    mut last: usize,
    before: &mut Before<'_, E>,
) -> Result<bool, E> {
    match last - first {
        0 | 1 => return Ok(true),
        2 => {
            last -= 1;
            if before(element(values, last), element(values, first))? {
                values.swap(first, last);
            }
            return Ok(true);
        }
        3 => {
            last -= 1;
            sort_three(values, first, first + 1, last, before)?;
            return Ok(true);
        }
        4 => {
            last -= 1;
            sort_four(values, first, first + 1, first + 2, last, before)?;
            return Ok(true);
        }
        5 => {
            last -= 1;
            sort_five(values, first, first + 1, first + 2, first + 3, last, before)?;
            return Ok(true);
        }
        _ => {}
    }
    // a range that needs more insertions than this is not almost sorted
    const LIMIT: u32 = 8;
    let mut previous = first + 2;
    sort_three(values, first, first + 1, previous, before)?;
    let mut insertions = 0;
    let mut current = previous + 1;
    while current != last {
        if before(element(values, current), element(values, previous))? {
            let value = values[current].clone();
            let mut hole = current;
            let mut scan = previous;
            loop {
                values[hole] = values[scan].clone();
                hole = scan;
                if hole == first {
                    break;
                }
                scan -= 1;
                if !before(&value, element(values, scan))? {
                    break;
                }
            }
            values[hole] = value;
            insertions += 1;
            if insertions == LIMIT {
                return Ok(current + 1 == last);
            }
        }
        previous = current;
        current += 1;
    }
    Ok(true)
}

/// Partitions `first..last` around its first element, keeping the elements
/// equal to it on the pivot's right, and answers the pivot's position with
/// whether the range was already partitioned.
fn partition_with_equals_on_right<E>(
    values: &mut [Variant],
    first: usize,
    last: usize,
    before: &mut Before<'_, E>,
) -> Result<(usize, bool), E> {
    let begin = first;
    let end = last;
    let pivot = values[first].clone();
    // the first element that is not below the pivot
    let mut left = first;
    loop {
        left += 1;
        if left == end || !before(element(values, left), &pivot)? {
            break;
        }
    }
    // the last element below the pivot
    let mut right = last;
    if left == begin + 1 {
        while right > left && !before(element(values, right - 1), &pivot)? {
            right -= 1;
        }
        if right > left {
            right -= 1;
        }
    } else {
        loop {
            if right == begin {
                break;
            }
            right -= 1;
            if before(element(values, right), &pivot)? {
                break;
            }
        }
    }
    let already_partitioned = left >= right;
    while left < right {
        values.swap(left, right);
        loop {
            left += 1;
            if left == end || !before(element(values, left), &pivot)? {
                break;
            }
        }
        loop {
            if right == begin {
                break;
            }
            right -= 1;
            if before(element(values, right), &pivot)? {
                break;
            }
        }
    }
    let pivot_position = left - 1;
    if begin != pivot_position {
        values[begin] = values[pivot_position].clone();
    }
    values[pivot_position] = pivot;
    Ok((pivot_position, already_partitioned))
}

/// Partitions `first..last` around its first element, keeping the elements
/// equal to it on the pivot's left, and answers the pivot's position.
fn partition_with_equals_on_left<E>(
    values: &mut [Variant],
    mut first: usize,
    mut last: usize,
    before: &mut Before<'_, E>,
) -> Result<usize, E> {
    let begin = first;
    let end = last;
    let pivot = values[first].clone();
    if before(&pivot, element(values, last - 1))? {
        loop {
            first += 1;
            if first == end || before(&pivot, element(values, first))? {
                break;
            }
        }
    } else {
        first += 1;
        while first < last && !before(&pivot, element(values, first))? {
            first += 1;
        }
    }
    if first < last {
        loop {
            if last == begin {
                break;
            }
            last -= 1;
            if !before(&pivot, element(values, last))? {
                break;
            }
        }
    }
    while first < last {
        values.swap(first, last);
        loop {
            first += 1;
            if first == end || before(&pivot, element(values, first))? {
                break;
            }
        }
        loop {
            if last == begin {
                break;
            }
            last -= 1;
            if !before(&pivot, element(values, last))? {
                break;
            }
        }
    }
    let pivot_position = first - 1;
    if begin != pivot_position {
        values[begin] = values[pivot_position].clone();
    }
    values[pivot_position] = pivot;
    Ok(first)
}

/// Orders `first..last` as a heap, which is how an introsort finishes a range
/// it has partitioned too often.
fn heap_sort<E>(
    values: &mut [Variant],
    first: usize,
    last: usize,
    before: &mut Before<'_, E>,
) -> Result<(), E> {
    make_heap(values, first, last, before)?;
    let mut end = last;
    while end - first > 1 {
        pop_heap(values, first, end, before)?;
        end -= 1;
    }
    Ok(())
}

/// Arranges `first..last` into a heap whose root is the greatest element.
fn make_heap<E>(
    values: &mut [Variant],
    first: usize,
    last: usize,
    before: &mut Before<'_, E>,
) -> Result<(), E> {
    let len = last - first;
    if len < 2 {
        return Ok(());
    }
    let mut start = (len - 2) / 2;
    loop {
        sift_down(values, first, len, start, before)?;
        if start == 0 {
            return Ok(());
        }
        start -= 1;
    }
}

/// Moves the last element of the heap `first..last` to its position and
/// restores the heap over what is left.
fn pop_heap<E>(
    values: &mut [Variant],
    first: usize,
    last: usize,
    before: &mut Before<'_, E>,
) -> Result<(), E> {
    let len = last - first;
    if len < 2 {
        return Ok(());
    }
    let top = values[first].clone();
    let hole = sift_down_unchecked(values, first, len, before)?;
    let bottom = last - 1;
    if hole == bottom {
        values[hole] = top;
        return Ok(());
    }
    values[hole] = values[bottom].clone();
    let hole = hole + 1;
    values[bottom] = top;
    sift_up(values, first, hole, before)?;
    Ok(())
}

/// Restores the heap below `start`, within `len` elements from `first`.
fn sift_down<E>(
    values: &mut [Variant],
    first: usize,
    len: usize,
    start: usize,
    before: &mut Before<'_, E>,
) -> Result<(), E> {
    if len < 2 || (len - 2) / 2 < start {
        return Ok(());
    }
    let mut child = 2 * start + 1;
    if child + 1 < len
        && before(
            element(values, first + child),
            element(values, first + child + 1),
        )?
    {
        child += 1;
    }
    if before(
        element(values, first + child),
        element(values, first + start),
    )? {
        return Ok(());
    }
    let top = values[first + start].clone();
    let mut hole = start;
    loop {
        values[first + hole] = values[first + child].clone();
        hole = child;
        if (len - 2) / 2 < child {
            break;
        }
        child = 2 * child + 1;
        if child + 1 < len
            && before(
                element(values, first + child),
                element(values, first + child + 1),
            )?
        {
            child += 1;
        }
        if !before(element(values, first + child), &top)? {
            break;
        }
    }
    values[first + hole] = top;
    Ok(())
}

/// Walks the greatest child down from the root of the heap `first..first+len`,
/// leaving the hole it ends at, without placing a value in it.
fn sift_down_unchecked<E>(
    values: &mut [Variant],
    first: usize,
    len: usize,
    before: &mut Before<'_, E>,
) -> Result<usize, E> {
    let mut hole = first;
    let mut child = 0;
    loop {
        child = 2 * child + 1;
        let position = first + child;
        if child + 1 < len && before(element(values, position), element(values, position + 1))? {
            child += 1;
        }
        let position = first + child;
        values[hole] = values[position].clone();
        hole = position;
        if child > (len - 2) / 2 {
            return Ok(hole);
        }
    }
}

/// Moves the element at `position` up the heap from `first` until its parent is
/// no greater than it.
fn sift_up<E>(
    values: &mut [Variant],
    first: usize,
    position: usize,
    before: &mut Before<'_, E>,
) -> Result<(), E> {
    let mut len = position - first;
    if len < 2 {
        return Ok(());
    }
    len = (len - 2) / 2;
    let mut parent = first + len;
    let mut child = position - 1;
    if !before(element(values, parent), element(values, child))? {
        return Ok(());
    }
    let value = values[child].clone();
    loop {
        values[child] = values[parent].clone();
        child = parent;
        if len == 0 {
            break;
        }
        len = (len - 1) / 2;
        parent = first + len;
        if !before(element(values, parent), &value)? {
            break;
        }
    }
    values[child] = value;
    Ok(())
}

/// Sorts `values` the way a stable sort does: the elements that compare equal
/// keep the order they were read in.
///
/// The scratch buffer holds one element per element of `values`, so every merge
/// writes into it and reads it back. `no_space` answers the failure of a buffer
/// that cannot be held.
fn stable_sort_values<E>(
    values: &mut [Variant],
    before: &mut Before<'_, E>,
    no_space: &dyn Fn() -> E,
) -> Result<(), E> {
    let len = values.len();
    if len == 0 {
        return Ok(());
    }
    let mut scratch = Vec::new();
    scratch.try_reserve(len).map_err(|_| no_space())?;
    scratch.resize(len, Variant::Void);
    stable_sort_range(values, 0, len, &mut scratch, 0, before)
}

/// Sorts `first..last` into `values`, ordering halves in `scratch` from
/// `scratch_at`.
fn stable_sort_range<E>(
    values: &mut [Variant],
    first: usize,
    last: usize,
    scratch: &mut [Variant],
    scratch_at: usize,
    before: &mut Before<'_, E>,
) -> Result<(), E> {
    let len = last - first;
    match len {
        0 | 1 => return Ok(()),
        2 => {
            if before(element(values, last - 1), element(values, first))? {
                values.swap(first, last - 1);
            }
            return Ok(());
        }
        _ => {}
    }
    let half = len / 2;
    let middle = first + half;
    stable_sort_move(values, first, middle, scratch, scratch_at, before)?;
    stable_sort_move(values, middle, last, scratch, scratch_at + half, before)?;
    merge_move_assign(
        scratch,
        Span::new(scratch_at, scratch_at + half),
        Span::new(scratch_at + half, scratch_at + len),
        values,
        first,
        before,
    )
}

/// Orders `first..last` into `scratch` from `scratch_at`, reading `values`.
fn stable_sort_move<E>(
    values: &mut [Variant],
    first: usize,
    last: usize,
    scratch: &mut [Variant],
    scratch_at: usize,
    before: &mut Before<'_, E>,
) -> Result<(), E> {
    let len = last - first;
    match len {
        0 => return Ok(()),
        1 => {
            scratch[scratch_at] = values[first].clone();
            return Ok(());
        }
        2 => {
            if before(element(values, last - 1), element(values, first))? {
                scratch[scratch_at] = values[last - 1].clone();
                scratch[scratch_at + 1] = values[first].clone();
            } else {
                scratch[scratch_at] = values[first].clone();
                scratch[scratch_at + 1] = values[last - 1].clone();
            }
            return Ok(());
        }
        _ => {}
    }
    if len <= 8 {
        return insertion_sort_move(values, first, last, scratch, scratch_at, before);
    }
    let half = len / 2;
    let middle = first + half;
    stable_sort_range(values, first, middle, scratch, scratch_at, before)?;
    stable_sort_range(values, middle, last, scratch, scratch_at + half, before)?;
    merge_move_construct(
        values,
        Span::new(first, middle),
        Span::new(middle, last),
        scratch,
        scratch_at,
        before,
    )
}

/// Orders `first..last` by insertion, writing the sorted elements into
/// `scratch` from `scratch_at`.
fn insertion_sort_move<E>(
    values: &[Variant],
    first: usize,
    last: usize,
    scratch: &mut [Variant],
    scratch_at: usize,
    before: &mut Before<'_, E>,
) -> Result<(), E> {
    if first == last {
        return Ok(());
    }
    scratch[scratch_at] = values[first].clone();
    let mut written = scratch_at + 1;
    let mut read = first + 1;
    while read != last {
        let mut hole = written;
        let mut scan = hole - 1;
        if before(element(values, read), element(scratch, scan))? {
            scratch[written] = scratch[scan].clone();
            hole -= 1;
            loop {
                if scan == scratch_at {
                    break;
                }
                scan -= 1;
                if !before(element(values, read), element(scratch, scan))? {
                    break;
                }
                scratch[hole] = scratch[scan].clone();
                hole -= 1;
            }
        }
        scratch[hole] = values[read].clone();
        written += 1;
        read += 1;
    }
    Ok(())
}

/// Merges the two ordered ranges of `source` into `into` from `result`.
///
/// An element of the second range is taken only when it goes before the first
/// range's element, so equal elements keep the first range's order.
fn merge_move_assign<E>(
    source: &[Variant],
    left: Span,
    right: Span,
    into: &mut [Variant],
    mut result: usize,
    before: &mut Before<'_, E>,
) -> Result<(), E> {
    let mut first = left.start;
    let mut second = right.start;
    while first != left.end {
        if second == right.end {
            while first != left.end {
                into[result] = source[first].clone();
                first += 1;
                result += 1;
            }
            return Ok(());
        }
        if before(element(source, second), element(source, first))? {
            into[result] = source[second].clone();
            second += 1;
        } else {
            into[result] = source[first].clone();
            first += 1;
        }
        result += 1;
    }
    while second != right.end {
        into[result] = source[second].clone();
        second += 1;
        result += 1;
    }
    Ok(())
}

/// Merges the two ordered ranges of `source` into `into` from `result`, taking
/// the elements out of the ranges as it goes.
fn merge_move_construct<E>(
    source: &[Variant],
    left: Span,
    right: Span,
    into: &mut [Variant],
    mut result: usize,
    before: &mut Before<'_, E>,
) -> Result<(), E> {
    let mut first = left.start;
    let mut second = right.start;
    loop {
        if first == left.end {
            while second != right.end {
                into[result] = source[second].clone();
                second += 1;
                result += 1;
            }
            return Ok(());
        }
        if second == right.end {
            while first != left.end {
                into[result] = source[first].clone();
                first += 1;
                result += 1;
            }
            return Ok(());
        }
        if before(element(source, second), element(source, first))? {
            into[result] = source[second].clone();
            second += 1;
        } else {
            into[result] = source[first].clone();
            first += 1;
        }
        result += 1;
    }
}

/// The elements an array's index space publishes.
///
/// A surface that owns a dense sequence answers its items directly, independent
/// of its `count` member. Any other surface is read through its index space:
/// its count, then one read per position.
fn elements_of(receiver: &dyn Dispatch) -> Result<Vec<Variant>, SortFailure> {
    if let Some(values) = receiver.dense_items() {
        return Ok(values);
    }
    let count = receiver
        .prop_get(&TjsString::from("count"), MemberFlags::NONE, None)
        .map_err(SortFailure::Refused)?;
    let count = count
        .to_integer()
        .map_err(|error| refused(conversion(error)))?;
    let count = usize::try_from(count).map_err(|_| refused(ArrayError::LengthOutOfRange))?;
    let mut values = Vec::new();
    values
        .try_reserve(count)
        .map_err(|_| refused(ArrayError::LengthOutOfRange))?;
    for index in 0..count {
        let position = i64::try_from(index).map_err(|_| refused(ArrayError::LengthOutOfRange))?;
        let value = receiver
            .prop_get_by_num(position, MemberFlags::NONE, None)
            .map_err(SortFailure::Refused)?;
        values.push(value);
    }
    Ok(values)
}

/// Writes the positions a partial sort changed back to the array's index space.
fn store_changed_elements(
    receiver: &dyn Dispatch,
    before: &[Variant],
    after: &[Variant],
) -> Result<(), SortFailure> {
    for (index, (was, now)) in before.iter().zip(after).enumerate() {
        if discern_equals(was, now) {
            continue;
        }
        let position = i64::try_from(index).map_err(|_| refused(ArrayError::LengthOutOfRange))?;
        receiver
            .prop_set_by_num(position, MemberFlags::NONE, now, None)
            .map_err(SortFailure::Refused)?;
    }
    Ok(())
}

/// Writes `values` back to the array's index space.
fn store_elements(receiver: &dyn Dispatch, values: &[Variant]) -> Result<(), SortFailure> {
    for (index, value) in values.iter().enumerate() {
        let position = i64::try_from(index).map_err(|_| refused(ArrayError::LengthOutOfRange))?;
        receiver
            .prop_set_by_num(position, MemberFlags::NONE, value, None)
            .map_err(SortFailure::Refused)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ArrayError, ArrayMember, ArrayObject, SortOrder, Variant, object_error, script_index,
    };
    use crate::vm::runtime::dictionary::StructError;
    use crate::vm::runtime::object::{Dispatch, MemberFlags, ObjectError};
    use crate::vm::runtime::stream::StreamError;
    use crate::vm::runtime::string::TjsString;
    use crate::vm::runtime::variant::VariantError;

    /// A name.
    fn text(name: &str) -> TjsString {
        TjsString::from(name)
    }

    /// The error a dispatch call answered, panicking with what it answered
    /// instead.
    fn error_of<T: std::fmt::Debug>(result: Result<T, ObjectError>) -> ObjectError {
        match result {
            Ok(value) => panic!("the call answered {value:?} instead of an error"),
            Err(error) => error,
        }
    }

    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:53-93
    #[test]
    fn a_numeric_name_is_an_index() {
        assert_eq!(script_index(&text("0")), Ok(Some(0)));
        assert_eq!(script_index(&text(" 12 ")), Ok(Some(12)));
        assert_eq!(script_index(&text("-2")), Ok(Some(-2)));
        assert_eq!(script_index(&text(" + 3")), Ok(Some(3)));
        // the rule reads digits and periods, and the index stops at the period
        assert_eq!(script_index(&text("2.9")), Ok(Some(2)));
        assert_eq!(script_index(&text("1.")), Ok(Some(1)));
        // a sign with no digit, a letter, and an empty or blank name are not
        // indexes
        assert_eq!(script_index(&text("-")), Ok(None));
        assert_eq!(script_index(&text(".5")), Ok(None));
        assert_eq!(script_index(&text("2x")), Ok(None));
        assert_eq!(script_index(&text("")), Ok(None));
        assert_eq!(script_index(&text("  ")), Ok(None));
        // digits beyond a 64-bit integer are a typed failure, not a wrap
        assert_eq!(
            script_index(&text("999999999999999999999999")),
            Err(ArrayError::IndexOutOfRange)
        );
    }

    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1389-1404
    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1596-1607
    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1618-1646
    #[test]
    fn a_hole_and_a_position_past_the_end_are_told_apart() {
        let array = ArrayObject::new();
        array
            .prop_set_by_num(2, MemberFlags::NONE, &Variant::from(1i64))
            .expect("the write grows the array");
        assert_eq!(array.len(), 3);
        // a hole is present and reads as the empty value
        assert!(matches!(
            array.prop_get_by_num(0, MemberFlags::MUST_EXIST),
            Ok(Variant::Void)
        ));
        // a position past the end reads as the empty value but does not exist
        assert!(matches!(
            array.prop_get_by_num(3, MemberFlags::NONE),
            Ok(Variant::Void)
        ));
        assert_eq!(
            error_of(array.prop_get_by_num(3, MemberFlags::MUST_EXIST)),
            ObjectError::MemberNotFound
        );
        // the read past the end did not grow the array
        assert_eq!(array.len(), 3);
        // a write at the count appends, and a write with the must-exist flag
        // does not grow
        array
            .prop_set_by_num(3, MemberFlags::NONE, &Variant::from(2i64))
            .expect("the write appends");
        assert_eq!(array.len(), 4);
        assert_eq!(
            error_of(array.prop_set_by_num(8, MemberFlags::MUST_EXIST, &Variant::from(3i64))),
            ObjectError::MemberNotFound
        );
        assert_eq!(array.len(), 4);
    }

    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1512-1538
    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1660-1684
    #[test]
    fn an_index_delete_shifts_and_a_negative_index_counts_from_the_end() {
        let array = ArrayObject::new();
        array
            .push(&[
                Variant::from(1i64),
                Variant::from(2i64),
                Variant::from(3i64),
            ])
            .expect("the values are appended");
        array
            .delete_member_by_num(-2)
            .expect("the middle element is removed");
        assert_eq!(array.len(), 2);
        assert!(matches!(
            array.prop_get_by_num(1, MemberFlags::NONE),
            Ok(Variant::Integer(3))
        ));
        assert_eq!(
            error_of(array.delete_member_by_num(2)),
            ObjectError::MemberNotFound
        );
    }

    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:145-222
    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:602-724
    #[test]
    fn the_sort_orders_are_the_letters() {
        assert_eq!(SortOrder::from_letter(Some('-')), SortOrder::Descending);
        assert_eq!(
            SortOrder::from_letter(Some('0')),
            SortOrder::NumericAscending
        );
        assert_eq!(SortOrder::from_letter(Some('a')), SortOrder::TextAscending);
        assert_eq!(SortOrder::from_letter(Some('?')), SortOrder::Ascending);
        assert_eq!(SortOrder::from_letter(None), SortOrder::Ascending);

        let array = ArrayObject::new();
        array
            .push(&[Variant::from("10"), Variant::from("9"), Variant::from("1")])
            .expect("the texts are appended");
        array
            .sort(SortOrder::NumericAscending, false)
            .expect("the values sort");
        let joined = array
            .join(&TjsString::from(","), false)
            .expect("the values join");
        assert_eq!(joined, TjsString::from("1,9,10"));
        array
            .sort(SortOrder::TextAscending, true)
            .expect("the values sort");
        let joined = array
            .join(&TjsString::from(","), false)
            .expect("the values join");
        assert_eq!(joined, TjsString::from("1,10,9"));
    }

    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1455-1509
    #[test]
    fn the_find_and_remove_comparison_is_by_kind() {
        let array = ArrayObject::new();
        array
            .push(&[Variant::from(1i64), Variant::from(1.0f64)])
            .expect("the numbers are appended");
        // an integer and a real are different values for this comparison
        assert_eq!(array.find(&Variant::from(1i64), 0), Ok(0));
        assert_eq!(array.find(&Variant::from(1.0f64), 0), Ok(1));
        assert_eq!(array.remove(&Variant::from(1i64), false), Ok(1));
        assert_eq!(array.len(), 1);
    }

    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:994-1031
    #[test]
    fn the_length_property_reads_and_writes_the_count() {
        let array = ArrayObject::new();
        array
            .prop_set(
                &text("length"),
                MemberFlags::ENSURE,
                &Variant::from(3i64),
                None,
            )
            .expect("the length grows the array");
        assert_eq!(array.len(), 3);
        assert!(matches!(
            array.prop_get(&text("length"), MemberFlags::NONE, None),
            Ok(Variant::Integer(3))
        ));
        array
            .prop_set(
                &text("count"),
                MemberFlags::NONE,
                &Variant::from(1i64),
                None,
            )
            .expect("the count shrinks the array");
        assert_eq!(array.len(), 1);
        // The reference truncates the integer to unsigned 32 bits before it
        // resizes, so a value above that width wraps to the low 32 bits.
        // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1013-1021
        array
            .prop_set(
                &text("length"),
                MemberFlags::NONE,
                &Variant::from(4294967297i64),
                None,
            )
            .expect("the length wraps to its low 32 bits");
        assert_eq!(array.len(), 1);
        array
            .prop_set(
                &text("length"),
                MemberFlags::NONE,
                &Variant::from(-4294967295i64),
                None,
            )
            .expect("a negative value wraps as an unsigned cast does");
        assert_eq!(array.len(), 1);
    }

    // reference/krkr2/cpp/core/tjs2/tjsOctPack.cpp:1002-1022
    #[test]
    fn pack_answers_the_null_object_when_no_byte_is_written() {
        let array = ArrayObject::new();
        assert!(matches!(
            array.pack(&text("i")),
            Ok(Variant::Object(closure)) if closure.is_null()
        ));
        array
            .push(&[Variant::from(1i64)])
            .expect("the value is appended");
        match array.pack(&text("i")) {
            Ok(Variant::Octet(octet)) => assert_eq!(octet.as_slice(), &[1, 0, 0, 0]),
            other => panic!("the pack answered {other:?}"),
        }
    }

    // reference/krkr2/cpp/core/tjs2/tjsOctPack.cpp:1005-1008
    #[test]
    fn a_pack_template_that_is_not_a_text_is_the_engine_refusal() {
        let array = ArrayObject::new();
        // the template is refused for its kind before a character of it is read
        assert_eq!(
            error_of(ArrayMember::Pack.call(&array, &[Variant::from(1i64)])),
            ObjectError::Engine(text("Invalid argument"))
        );
        // a call that also gives more arguments reaches the same refusal
        assert_eq!(
            error_of(ArrayMember::Pack.call(
                &array,
                &[
                    Variant::from(1i64),
                    Variant::from(2i64),
                    Variant::from(3i64),
                ],
            )),
            ObjectError::Engine(text("Invalid argument"))
        );
        // a call with no template is the count refusal, before any of that
        assert_eq!(
            error_of(ArrayMember::Pack.call(&array, &[])),
            ObjectError::ParameterCount
        );
    }

    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:490-560
    #[test]
    fn split_uses_every_pattern_character_as_a_boundary() {
        let array = ArrayObject::new();
        array
            .split(
                &Variant::from(",;"),
                &Variant::from("a,b;c"),
                &Variant::Void,
            )
            .expect("the text splits");
        assert_eq!(array.len(), 3);
        let second = array
            .prop_get_by_num(1, MemberFlags::NONE)
            .expect("the field is present")
            .to_string()
            .expect("the field has a text");
        assert_eq!(second, TjsString::from("b"));
        // a boundary that leaves an empty field is skipped with the purge flag
        array
            .split(
                &Variant::from(","),
                &Variant::from("a,,b,"),
                &Variant::from(1i64),
            )
            .expect("the text splits");
        assert_eq!(array.len(), 2);
        let last = array
            .prop_get_by_num(1, MemberFlags::NONE)
            .expect("the field is present")
            .to_string()
            .expect("the field has a text");
        assert_eq!(last, TjsString::from("b"));
    }

    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:544-551
    #[test]
    fn the_split_member_answers_the_array_it_split() {
        let array = ArrayObject::rc_new();
        let answer = ArrayMember::Split
            .call(&array, &[Variant::from(","), Variant::from("a,b")])
            .expect("the text splits");
        let Variant::Object(closure) = &answer else {
            panic!("the member answered {answer:?} instead of an object");
        };
        let answered = closure.object().expect("the answer names an object");
        // the answer is the array the call reached, not a copy of its values
        assert_eq!(answered.object_id(), array.object_id());
        answered
            .prop_set_by_num(0, MemberFlags::NONE, &Variant::from(7i64), None)
            .expect("the answer writes the array's own storage");
        assert!(matches!(
            array.prop_get_by_num(0, MemberFlags::NONE),
            Ok(Variant::Integer(7))
        ));
    }

    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:242-250
    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:341-386
    // reference/krkr2/cpp/core/tjs2/tjsError.h:263,267,272,294,330
    #[test]
    fn a_structured_failure_carries_the_text_a_script_reads() {
        let cases = [
            (
                StructError::Stream(StreamError::CannotOpen {
                    name: text("absent.bin"),
                }),
                "Cannot open storage absent.bin",
            ),
            (
                StructError::Text(VariantError::Convert {
                    to: "string",
                    value: text("(string)\"a\""),
                }),
                "the value cannot be converted to string",
            ),
            (StructError::Read, "Read error"),
            (StructError::InvalidArgument, "Invalid argument"),
            (
                StructError::NotAContainer,
                "Specify a Dictionary object or an Array object",
            ),
            (StructError::NullAccess, "Accessing to nullptr object"),
            (StructError::LengthOutOfRange, "the length is out of range"),
        ];
        for (error, expected) in cases {
            assert_eq!(
                error.into_dispatch_error(),
                ObjectError::Engine(text(expected))
            );
        }
        assert_eq!(
            StructError::Members(ObjectError::CallNotServed).into_dispatch_error(),
            ObjectError::CallNotServed
        );
        assert_eq!(
            StructError::InvalidObject.into_dispatch_error(),
            ObjectError::InvalidObject
        );
    }

    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:731-749 — assign reads
    // the closure's ObjThis before its Object.
    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:752-772 — assignStruct makes
    // the same choice.
    #[test]
    fn assign_reads_the_closure_receiver_before_its_object() {
        use crate::vm::runtime::object::CustomObject;
        use crate::vm::runtime::variant::Closure;
        use std::rc::Rc;

        let source: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        let receiver: Rc<dyn Dispatch> = Rc::new(CustomObject::new(Vec::new()));
        receiver
            .prop_set(
                &text("outside"),
                MemberFlags::ENSURE,
                &Variant::from(2i64),
                None,
            )
            .expect("the receiver holds a member");
        let bound = Closure::with(Some(Rc::clone(&source)), Some(Rc::clone(&receiver)));
        let array = ArrayObject::new();
        array
            .func_call(
                &text("assign"),
                Some(std::slice::from_ref(&Variant::Object(bound))),
                None,
            )
            .expect("assign copies the receiver");
        assert_eq!(array.len(), 2);
        assert!(matches!(
            array.prop_get_by_num(0, MemberFlags::NONE),
            Ok(Variant::String(name)) if name == text("outside")
        ));
        assert!(matches!(
            array.prop_get_by_num(1, MemberFlags::NONE),
            Ok(Variant::Integer(2))
        ));

        let object = ArrayObject::new();
        object
            .prop_set_by_num(0, MemberFlags::NONE, &Variant::from(1i64))
            .expect("the object holds one value");
        let object: Rc<dyn Dispatch> = Rc::new(object);
        let receiver = ArrayObject::new();
        receiver
            .prop_set_by_num(0, MemberFlags::NONE, &Variant::from(9i64))
            .expect("the receiver holds one value");
        let receiver: Rc<dyn Dispatch> = Rc::new(receiver);
        let bound = Closure::with(Some(Rc::clone(&object)), Some(Rc::clone(&receiver)));
        let target = ArrayObject::new();
        target
            .assign_struct(&Variant::Object(bound))
            .expect("assignStruct copies the receiver");
        assert_eq!(target.len(), 1);
        assert!(matches!(
            target.prop_get_by_num(0, MemberFlags::NONE),
            Ok(Variant::Integer(9))
        ));
    }

    // reference/krkr2/cpp/core/tjs2/tjsArray.cpp:1518-1527
    // reference/krkr2/cpp/core/tjs2/tjsError.h:294
    #[test]
    fn a_length_out_of_range_names_the_engines_range_message() {
        assert_eq!(
            object_error(ArrayError::LengthOutOfRange),
            ObjectError::Engine(text("The value is out of the range"))
        );
    }

    // reference/krkr2/cpp/core/tjs2/tjsInterCodeExec.cpp:1376-1384 — a
    // std::exception the element resize throws is converted to the raise
    // carrying e.what(), and libstdc++ writes std::bad_alloc there.
    #[test]
    fn a_failed_resize_names_the_allocators_message() {
        assert_eq!(
            object_error(ArrayError::AllocationFailed),
            ObjectError::Engine(text("std::bad_alloc"))
        );
    }
}
