//! The font registry: the faces an engine registered, the names they answer
//! to, and the two roles a face can hold.
//!
//! One registry holds every face the engine knows: the faces a script
//! resolved, the faces `System.addFont` registered and the faces the
//! composition root installed. The registry keeps the registration order,
//! because the order decides two script-visible things:
//!
//! * the default face is the oldest registered entry, and
//! * the registered-name list is newest first and leaves the oldest name out.
//!
//! The registry holds the one role a face can hold:
//!
//! * the **default face** is the oldest registered entry. It supplies the
//!   metrics of a face name that resolves to nothing, so the composition
//!   root installs the host's own default font there. It is also the face the
//!   per-character fallback reaches for when the requested face does not
//!   carry a character.
//!
//! The names a face answers to are the family names its name table carries,
//! so a face is found under each of them. A name that only a caller knows
//! (the string a script asked for) is an *alias*: it resolves the face but
//! stays out of the registered-name list.

use render::Font;

use crate::hasher::{Map, map};

/// A registered font face.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub struct FontId(usize);

impl FontId {
    /// Returns the registration index of this face.
    pub const fn index(self) -> usize {
        self.0
    }

    /// A key for an in-memory cache test.
    #[cfg(test)]
    pub(crate) const fn test_key(index: usize) -> Self {
        Self(index)
    }
}

/// One registered face: the L1 rasterizer face, the family name the shaping
/// database selects it under and the names it answers to.
#[derive(Debug)]
#[non_exhaustive]
pub struct FontFace {
    /// The names the face answers to, in registration order.
    pub names: Vec<String>,
    /// The family name the shaping database selects the face under.
    pub family: String,
    /// The L1 rasterizer face.
    pub render: Font,
}

/// The registry of the faces an engine knows.
///
/// The registry is the single source of truth for "which faces exist and what
/// are they called". It owns no shaping state and no cache: the shaping
/// database and the per-character caches belong to the text engine that owns
/// the registry.
#[derive(Debug)]
pub struct FontRegistry {
    /// The registered faces, indexed by [`FontId`].
    faces: Vec<FontFace>,
    /// Every known name → the face it resolves, in lower case.
    by_name: Map<String, FontId>,
    /// The registered names, newest first.
    ///
    /// A name that is registered again moves to the front, so the last entry
    /// is the oldest name and the face it resolves is the default face.
    order: Vec<String>,
    /// Explicit default face when the host default face is resolved after a
    /// script face was already registered.
    default_override: Option<FontId>,
}

impl Default for FontRegistry {
    fn default() -> Self {
        Self {
            faces: Vec::new(),
            by_name: map(),
            order: Vec::new(),
            default_override: None,
        }
    }
}

impl FontRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a face and returns its id.
    ///
    /// The face's names resolve it from now on; the first name that was
    /// registered is the oldest name, so the face it resolves is the default
    /// face until another name is registered.
    pub fn register(&mut self, face: FontFace) -> FontId {
        let id = FontId(self.faces.len());
        for name in &face.names {
            self.insert_name(name, id);
        }
        self.faces.push(face);
        id
    }

    /// Registers a face as the host default face (oldest in registration
    /// order), without overriding names already claimed by script-registered
    /// faces.
    pub(crate) fn register_host_default(&mut self, face: FontFace) -> FontId {
        let id = FontId(self.faces.len());
        for name in &face.names {
            let key = name.to_lowercase();
            self.by_name.entry(key).or_insert(id);
            if !self
                .order
                .iter()
                .any(|entry| entry.eq_ignore_ascii_case(name))
            {
                self.order.push(name.clone());
            }
        }
        self.faces.push(face);
        self.default_override = Some(id);
        id
    }

    /// Resolves `name` to a face if not already mapped, without adding it to
    /// the registered-name list.
    pub(crate) fn alias_if_absent(&mut self, name: &str, id: FontId) {
        self.by_name.entry(name.to_lowercase()).or_insert(id);
    }

    /// Resolves `name` to a face, without adding it to the registered-name
    /// list.
    ///
    /// An alias is the name a caller asked for (a face name with a
    /// comma-separated candidate list, a storage path): it must resolve the
    /// same face on the next lookup, but it is not a name the face itself
    /// carries.
    pub fn alias(&mut self, name: &str, id: FontId) {
        self.by_name.insert(name.to_lowercase(), id);
    }

    /// Returns the face registered under `name` (case-insensitive).
    pub fn by_name(&self, name: &str) -> Option<FontId> {
        self.by_name.get(&name.to_lowercase()).copied()
    }

    /// Returns the registered face `id`, if it is registered.
    pub fn face(&self, id: FontId) -> Option<&FontFace> {
        self.faces.get(id.index())
    }

    /// The registered names, newest first.
    pub fn names(&self) -> &[String] {
        &self.order
    }

    /// The registered names a font list reports: newest first, without the
    /// default face's name.
    ///
    /// The default face's name is the one the default face is registered
    /// under, so a registry that holds a single name reports an empty list.
    pub fn list_names(&self) -> Vec<String> {
        let mut names = self.order.clone();
        if let Some(default) = self.default_name() {
            names.retain(|name| name != default);
        }
        names
    }

    /// The name the default face is registered under: the face's first name.
    pub fn default_name(&self) -> Option<&str> {
        self.default_face()
            .and_then(|id| self.face(id))
            .and_then(|face| face.names.first())
            .map(String::as_str)
    }

    /// The default face: the host default face when installed, otherwise the
    /// oldest registered face.
    ///
    /// The default face supplies the metrics of a face name that resolves to
    /// nothing, so the composition root installs the host's own default font.
    pub fn default_face(&self) -> Option<FontId> {
        self.default_override
            .or_else(|| (!self.faces.is_empty()).then_some(FontId(0)))
    }

    /// The number of registered faces.
    pub fn len(&self) -> usize {
        self.faces.len()
    }

    /// Returns `true` when no face is registered.
    pub fn is_empty(&self) -> bool {
        self.faces.is_empty()
    }

    /// Records `name` as resolving to `id` and moves it to the front of the
    /// registered-name list.
    fn insert_name(&mut self, name: &str, id: FontId) {
        let key = name.to_lowercase();
        self.order.retain(|entry| entry.to_lowercase() != key);
        self.by_name.insert(key, id);
        self.order.insert(0, name.to_string());
    }
}
