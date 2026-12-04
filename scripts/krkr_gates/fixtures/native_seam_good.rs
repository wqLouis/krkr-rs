//! Fixture: the member-table shapes the Rust seam parser must read.
//!
//! This is not compiled. It exercises a literal name, a const string name,
//! names bound by a loop over an array, an enum `ALL` table, a generated table,
//! a helper returning `MemberFn`, and both branches of a `match`.

use tjs::native_seam::{self, MemberFn, NativeClass};

const CLASS_NAME: &str = "SeamGenerated";
const NAMES: [&str; 2] = ["loopFirst", "loopSecond"];

enum SeamMember {
    Finalize,
    Constant,
    Method,
}

impl SeamMember {
    const ALL: &'static [SeamMember] = &[Self::Finalize, Self::Constant, Self::Method];

    fn name(self) -> &'static str {
        match self {
            Self::Finalize => "finalize",
            Self::Constant => "constant",
            Self::Method => "method",
        }
    }
}

enum GeneratedMember {
    One,
    Two,
}

impl GeneratedMember {
    const ALL: &'static [GeneratedMember] = &[Self::One, Self::Two];

    fn name(self) -> &'static str {
        match self {
            Self::One => "generatedOne",
            Self::Two => "generatedTwo",
        }
    }
}

fn read_only() -> MemberFn {
    native_seam::property::<u8>(
        |_payload| Ok(0),
        None::<fn(&mut u8, &u8) -> Result<u8, ()>>,
        |_| (),
    )
}

fn widget_class() -> NativeClass {
    let mut table: Vec<(&'static str, MemberFn)> = Vec::new();
    table.push(("literal", native_seam::instance(move |_: &mut u8, _, _| Ok(0))));
    table.push(("constValue", native_seam::value(|_| 0)));
    table.push((
        "receiverReadOnly",
        native_seam::property_with_receiver(|_: &u8, _receiver| Ok(0), None, |_| ()),
    ));
    table.push((
        "receiverWritable",
        native_seam::property_with_receiver(
            |_: &u8, _receiver| Ok(0),
            Some(|_: &mut u8, _: &u8, _receiver| Ok(0)),
            |_| (),
        ),
    ));
    table.push((
        "classReadOnly",
        native_seam::class_property(|| Ok(0), None::<fn(&u8) -> Result<u8, ()>>),
    ));
    table.push((
        "classWritable",
        native_seam::class_property(|| Ok(0), Some(|_| Ok(0))),
    ));
    for (index, name) in NAMES.iter().enumerate() {
        table.push((name, read_only()));
    }
    for &member in SeamMember::ALL {
        let function = match member {
            SeamMember::Finalize => native_seam::finalizer(),
            _ => native_seam::refused_instance(move |_: &mut u8, _, _| Ok(0)),
        };
        table.push((member.name(), function));
    }
    NativeClass::new("SeamWidget", (), table, None)
}

macro_rules! fixture_prop {
    ($get:expr, $set:expr) => {
        native_seam::property(|_: &u8| Ok(0), $set, |_| ())
    };
}

macro_rules! fixture_method {
    ($body:expr) => {
        native_seam::instance($body)
    };
}

fn fixture_factory(
    name: &'static str,
    emote: bool,
    table: Vec<(&'static str, MemberFn)>,
) -> NativeClass {
    NativeClass::new(name, (), table, None)
}

fn special_members(emote: bool) -> Vec<(&'static str, MemberFn)> {
    let mut table: Vec<(&'static str, MemberFn)> = Vec::new();
    if emote {
        table.push(("specialEmote", native_seam::value(|_| 0)));
    }
    table
}

fn fixture_build(name: &'static str, emote: bool) -> NativeClass {
    let mut table: Vec<(&'static str, MemberFn)> = Vec::new();
    table.push(("base", native_seam::value(|_| 0)));
    table.push((
        "macroReadOnly",
        fixture_prop!(|_: &u8| Ok(0), None),
    ));
    table.push((
        "macroWritable",
        fixture_prop!(
            |_: &u8| Ok(0),
            Some(|_: &mut u8, _: &u8| Ok(0))
        ),
    ));
    table.push((
        "macroMethod",
        fixture_method!(|_: &mut u8, _, _| Ok(0)),
    ));
    if emote {
        table.push(("emoteOnly", native_seam::value(|_| 0)));
    }
    for (name, function) in special_members(emote) {
        table.push((name, function));
    }
    fixture_factory(name, emote, table)
}

fn base_fixture() -> NativeClass {
    fixture_build("FixtureBase", false)
}

fn emote_fixture() -> NativeClass {
    fixture_build("FixtureEmote", true)
}

fn inert_member() -> MemberFn {
    native_seam::hidden_member(|_class, _arguments, _objthis| Ok(0))
}

fn register_added(globals: &()) -> Result<(), ()> {
    let add_member = |name: &'static str, function: MemberFn| {
        registry::add_member(globals, "FixtureAdded", name, function)
    };
    for (name, make_member) in [("attached", inert_member as fn() -> MemberFn)] {
        add_member(name, make_member())?;
    }
    Ok(())
}

fn generated_class() -> NativeClass {
    let table: Vec<(&'static str, MemberFn)> = GeneratedMember::ALL
        .iter()
        .map(|&member| (member.name(), native_seam::static_member(|_, _, _| Ok(0))))
        .collect();
    NativeClass::new(CLASS_NAME, (), table, None)
}
