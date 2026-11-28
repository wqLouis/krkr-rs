//! The script text a frame came from, and the place in it a code position
//! names.
//!
//! A context outlives the block that made it: a declared function is a value
//! the global object holds, and the script that declared it has finished
//! running by the time the function is called. The text, the line table and the
//! context's source positions therefore travel with each context, so a failure
//! in that function can still name the script and the line it came from.

use std::rc::Rc;

use crate::vm::codegen::context::SourcePos;

use super::build::Line;

/// A script's own text, its line table, and the line offset its caller reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ScriptText {
    /// The name the script's block was labelled with.
    name: String,
    /// The script's text.
    text: String,
    /// The lines of the script, in the order they start.
    lines: Vec<Line>,
    /// The line-number offset the caller gave the block.
    lineofs: i32,
}

impl ScriptText {
    /// The text of a script labelled `name`, with its line table and offset.
    pub(crate) fn new(name: &str, text: &str, lines: Vec<Line>, lineofs: i32) -> Self {
        Self {
            name: name.to_string(),
            text: text.to_string(),
            lines,
            lineofs,
        }
    }

    /// The name the script's block was labelled with.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// The script's text.
    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// The one-based line a place in the script falls on, with the caller's
    /// offset applied.
    ///
    /// `None` when the script has no line table or the place is before its
    /// first line.
    pub(crate) fn line_of(&self, position: i32) -> Option<usize> {
        let after = self.lines.partition_point(|line| line.position <= position);
        let index = after.checked_sub(1)?;
        let line = i64::try_from(index).ok()? + 1 + i64::from(self.lineofs);
        usize::try_from(line.max(1)).ok()
    }
}

/// Where a context's code positions fall in the script that compiled it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FrameSource {
    /// The script the context was compiled from.
    script: Rc<ScriptText>,
    /// The places in the script its code positions came from.
    positions: Rc<[SourcePos]>,
}

impl FrameSource {
    /// A frame source for `script`, placed through `positions`.
    pub(crate) fn new(script: Rc<ScriptText>, positions: Rc<[SourcePos]>) -> Self {
        Self { script, positions }
    }

    /// The script and line the code position at `position` names.
    ///
    /// `None` when the context has no source positions: a compiled container
    /// carries none, and a position it names cannot be placed in text.
    pub(crate) fn place(&self, position: usize) -> Option<PlacedFrame> {
        let source_position = source_position(&self.positions, position)?;
        let line = self.script.line_of(source_position)?;
        Some(PlacedFrame {
            script: Rc::clone(&self.script),
            line,
        })
    }
}

/// A frame's script and line, ready for a failure report.
#[derive(Clone, Debug)]
pub(crate) struct PlacedFrame {
    /// The script the frame belongs to.
    pub(crate) script: Rc<ScriptText>,
    /// The one-based line the frame's code position names.
    pub(crate) line: usize,
}

impl PlacedFrame {
    /// The name of the script the frame belongs to.
    pub(crate) fn name(&self) -> &str {
        self.script.name()
    }
}

/// The place in the script that the `position`-th word of a context's code
/// came from.
///
/// A position before the first label answers the first label's place, which is
/// the place the instruction most nearly came from; `None` when the context
/// holds no label.
pub(crate) fn source_position(labels: &[SourcePos], position: usize) -> Option<i32> {
    // A position past every word an instruction can have names no label, so the
    // last label answers.
    let after = i32::try_from(position).map_or(labels.len(), |position| {
        labels.partition_point(|entry| entry.code_pos <= position)
    });
    labels
        .get(after.saturating_sub(1))
        .map(|entry| entry.source_pos)
}
