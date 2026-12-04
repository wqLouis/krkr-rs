//! The expression arena the parser builds.
//!
//! Nodes live inside a contiguous [`NodeTree`] arena in creation order and are
//! addressed by their [`NodeId`]. Constant expressions fold during construction.
//! Statements reclaim completed subtrees with [`Nodes::mark`] and
//! [`Nodes::truncate`] so the arena stays compact across large scripts.

use crate::vm::codegen::folding;
use crate::vm::codegen::node::{NodeId, NodeRef, NodeTree, TreeMark};
use crate::vm::codegen::token;
use crate::vm::codegen::value::Value;

/// The parser's expression node arena.
#[derive(Clone, Debug, Default)]
pub struct Nodes {
    tree: NodeTree,
}

impl Nodes {
    /// Captures the current allocation watermark for statement-level rollback.
    #[inline(always)]
    pub fn mark(&self) -> TreeMark {
        self.tree.mark()
    }

    /// Rewinds the arena to a captured watermark while keeping allocated buffers.
    #[inline(always)]
    pub fn truncate(&mut self, mark: TreeMark) {
        self.tree.truncate(mark);
    }

    /// The number of live nodes in the arena.
    pub fn len(&self) -> usize {
        self.tree.len()
    }

    /// Whether no node is live.
    pub fn is_empty(&self) -> bool {
        self.tree.is_empty()
    }

    /// Borrows a node by its index.
    #[inline(always)]
    pub fn node_ref(&self, index: NodeId) -> NodeRef<'_> {
        self.tree.get(index)
    }

    /// Allocates an empty leaf node with an opcode and position.
    #[inline(always)]
    pub fn make_np0(&mut self, opcode: i32, position: i32) -> NodeId {
        self.tree.make_np0(opcode, position)
    }

    /// Allocates a leaf node carrying a value directly.
    #[inline(always)]
    pub fn make_val(&mut self, opcode: i32, position: i32, value: Value) -> NodeId {
        self.tree.make_val(opcode, position, value)
    }

    /// Allocates a unary node, folding when the child is a constant.
    #[inline]
    pub fn make_np1(&mut self, opcode: i32, position: i32, child: Option<NodeId>) -> NodeId {
        if let Some(child_id) = child {
            let view = self.tree.get(child_id);
            if view.is_const()
                && let Some(value) = view.value()
                && let Some(folded) = folding::fold_unary(opcode, value)
            {
                return self.tree.make_val(token::T_CONSTVAL, position, folded);
            }
        }
        self.tree
            .make_with_children(opcode, position, 1, [child, None, None])
    }

    /// Allocates a binary node, folding when both children are constants.
    #[inline]
    pub fn make_np2(
        &mut self,
        opcode: i32,
        position: i32,
        first: Option<NodeId>,
        second: Option<NodeId>,
    ) -> NodeId {
        if let (Some(first_id), Some(second_id)) = (first, second) {
            let first_view = self.tree.get(first_id);
            let second_view = self.tree.get(second_id);
            if first_view.is_const()
                && second_view.is_const()
                && let (Some(left), Some(right)) = (first_view.value(), second_view.value())
                && let Some(folded) = folding::fold_binary(opcode, left, right)
            {
                return self.tree.make_val(token::T_CONSTVAL, position, folded);
            }
        }
        self.tree
            .make_with_children(opcode, position, 2, [first, second, None])
    }

    /// Allocates a ternary node.
    #[inline]
    pub fn make_np3(
        &mut self,
        opcode: i32,
        position: i32,
        first: Option<NodeId>,
        second: Option<NodeId>,
        third: Option<NodeId>,
    ) -> NodeId {
        self.tree
            .make_with_children(opcode, position, 3, [first, second, third])
    }

    /// Replaces the opcode of an existing node.
    #[inline(always)]
    pub fn set_opcode(&mut self, index: NodeId, opcode: i32) {
        self.tree.set_opcode(index, opcode);
    }

    /// Appends a child node to an existing node.
    #[inline(always)]
    pub fn add_child(&mut self, index: NodeId, child: NodeId) {
        self.tree.add_child(index, Some(child));
    }
}
