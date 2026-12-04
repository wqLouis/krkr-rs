//! The compile-time name space of a context.
//!
//! The generator gives every local variable a register. The name space
//! is what maps a name to that register: a name that is added gets the
//! next free register of the level it was added in, and a name that is
//! removed frees its register again — the register is not reused, so a
//! name that is added, removed and added again gets a *new* register.

/// The name space of a context.
///
/// Symbols from all nested lexical levels live in one flat vector; `levels`
/// stores the starting index of each open level so entering or leaving a block
/// does not allocate a separate vector per scope.
#[derive(Clone, Debug, Default)]
pub struct LocalNamespace {
    /// Active symbols and removed-symbol holes across all open levels.
    symbols: Vec<Option<String>>,
    /// Starting offset in [`Self::symbols`] for each open lexical level.
    levels: Vec<usize>,
    /// The greatest number of local variables the name space held.
    pub max_count: i32,
}

impl LocalNamespace {
    /// A name space with no level.
    pub fn new() -> Self {
        Self::default()
    }

    /// The number of local variables the name space holds.
    #[inline]
    pub fn count(&self) -> i32 {
        self.symbols.len() as i32
    }

    /// The place of a name in the name space, or `-1` when it is not there.
    #[inline]
    pub fn find(&self, name: &str) -> i32 {
        for (index, symbol) in self.symbols.iter().enumerate().rev() {
            if let Some(symbol) = symbol
                && symbol == name
            {
                return index as i32;
            }
        }
        -1
    }

    /// The depth of the name space.
    #[inline]
    pub fn level(&self) -> i32 {
        self.levels.len() as i32
    }

    /// Adds a name to the top level.
    ///
    /// A name space with no level is the global one; the name goes
    /// nowhere.
    pub fn add(&mut self, name: &str) {
        let Some(&start) = self.levels.last() else {
            return;
        };
        let top = &mut self.symbols[start..];
        let mut first_hole = None;
        for (index, slot) in top.iter().enumerate() {
            match slot {
                Some(symbol) => {
                    if symbol == name {
                        return;
                    }
                }
                None => {
                    if first_hole.is_none() {
                        first_hole = Some(index);
                    }
                }
            }
        }
        if let Some(index) = first_hole {
            top[index] = Some(name.to_string());
        } else {
            self.symbols.push(Some(name.to_string()));
        }
    }

    /// Removes a name from the level that holds it.
    pub fn remove(&mut self, name: &str) {
        for slot in self.symbols.iter_mut().rev() {
            if let Some(symbol) = slot
                && symbol == name
            {
                *slot = None;
                return;
            }
        }
    }

    /// Records the current count as a candidate for the greatest count.
    #[inline]
    pub fn commit(&mut self) {
        let count = self.count();
        if self.max_count < count {
            self.max_count = count;
        }
    }

    /// Opens a level.
    #[inline]
    pub fn push(&mut self) {
        self.levels.push(self.symbols.len());
    }

    /// Closes the top level.
    #[inline]
    pub fn pop(&mut self) {
        if self.levels.is_empty() {
            return;
        }
        // the count is taken with the level still there: the variables of
        // the level took their registers, so they are counted
        self.commit();
        if let Some(start) = self.levels.pop() {
            self.symbols.truncate(start);
        }
    }

    /// Closes every level.
    pub fn clear(&mut self) {
        if !self.levels.is_empty() {
            self.commit();
            self.levels.clear();
            self.symbols.clear();
        }
    }
}
