//! The expression tree the generator walks.
//!
//! Nodes live in a contiguous arena (`NodeTree`) without per-node heap
//! allocations or refcount overhead. The tree holds each node's opcode,
//! script position, optional value index into `NodeTree::values`, and up to
//! three inline child indices (or an index into `NodeTree::extra` for array
//! and dictionary literals). The parser reuses the arena across statements via
//! LIFO `mark`/`truncate`.

use std::rc::Rc;

use super::value::Value;

/// Index of a node inside a [`NodeTree`].
pub type NodeId = u32;

/// Sentinel value indicating no child or no stored value.
const ABSENT: u32 = u32::MAX;

/// Snapshot of arena lengths for LIFO rollback across statements.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TreeMark {
    nodes: usize,
    values: usize,
    extra: usize,
}

/// Compact `Copy` representation of one AST node inside a [`NodeTree`].
#[derive(Clone, Copy, Debug)]
struct NodeData {
    opcode: i32,
    position: i32,
    value: u32,
    child_len: u32,
    children: [u32; 3],
}

/// Arena owning expression nodes produced by the parser.
#[derive(Clone, Debug, Default)]
pub struct NodeTree {
    nodes: Vec<NodeData>,
    values: Vec<Value>,
    extra: Vec<Vec<u32>>,
}

impl NodeTree {
    /// Creates an empty arena.
    pub fn new() -> Self {
        Self::default()
    }

    /// Captures the current lengths of the arena buffers.
    #[inline(always)]
    pub fn mark(&self) -> TreeMark {
        TreeMark {
            nodes: self.nodes.len(),
            values: self.values.len(),
            extra: self.extra.len(),
        }
    }

    /// Rewinds the arena to a captured [`TreeMark`], retaining heap capacity.
    #[inline(always)]
    pub fn truncate(&mut self, mark: TreeMark) {
        self.nodes.truncate(mark.nodes);
        self.values.truncate(mark.values);
        self.extra.truncate(mark.extra);
    }

    /// Number of live nodes in the arena.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether the arena holds no nodes.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Allocates a leaf node with no children and no value.
    #[inline(always)]
    pub fn make_np0(&mut self, opcode: i32, position: i32) -> NodeId {
        let id = self.nodes.len() as NodeId;
        self.nodes.push(NodeData {
            opcode,
            position,
            value: ABSENT,
            child_len: 0,
            children: [ABSENT, ABSENT, ABSENT],
        });
        id
    }

    /// Allocates a leaf node carrying a value.
    #[inline(always)]
    pub fn make_val(&mut self, opcode: i32, position: i32, value: Value) -> NodeId {
        let value_id = self.values.len() as u32;
        self.values.push(value);
        let id = self.nodes.len() as NodeId;
        self.nodes.push(NodeData {
            opcode,
            position,
            value: value_id,
            child_len: 0,
            children: [ABSENT, ABSENT, ABSENT],
        });
        id
    }

    /// Allocates a node with up to three inline children.
    #[inline(always)]
    pub fn make_with_children(
        &mut self,
        opcode: i32,
        position: i32,
        child_len: u32,
        children: [Option<NodeId>; 3],
    ) -> NodeId {
        let id = self.nodes.len() as NodeId;
        self.nodes.push(NodeData {
            opcode,
            position,
            value: ABSENT,
            child_len,
            children: [
                children[0].unwrap_or(ABSENT),
                children[1].unwrap_or(ABSENT),
                children[2].unwrap_or(ABSENT),
            ],
        });
        id
    }

    /// Appends a child (possibly absent) to an existing node.
    #[inline]
    pub fn add_child(&mut self, parent: NodeId, child: Option<NodeId>) {
        let child_raw = child.unwrap_or(ABSENT);
        let data = &mut self.nodes[parent as usize];
        let len = data.child_len as usize;
        if len < 3 {
            data.children[len] = child_raw;
            data.child_len += 1;
            return;
        }
        if len == 3 {
            let mut buffered = Vec::with_capacity(8);
            buffered.push(data.children[0]);
            buffered.push(data.children[1]);
            buffered.push(data.children[2]);
            buffered.push(child_raw);
            let extra_idx = self.extra.len() as u32;
            self.extra.push(buffered);
            data.children[0] = extra_idx;
            data.child_len = 4;
            return;
        }
        let extra_idx = data.children[0] as usize;
        self.extra[extra_idx].push(child_raw);
        data.child_len += 1;
    }

    /// Replaces the opcode of an existing node.
    #[inline(always)]
    pub fn set_opcode(&mut self, id: NodeId, opcode: i32) {
        self.nodes[id as usize].opcode = opcode;
    }

    /// Borrows a node by index.
    #[inline(always)]
    pub fn get(&self, id: NodeId) -> NodeRef<'_> {
        NodeRef { tree: self, id }
    }

    /// Borrows the root node (index 0) of a frozen subtree.
    #[inline(always)]
    pub fn root(&self) -> NodeRef<'_> {
        NodeRef { tree: self, id: 0 }
    }

    /// Clones only the subtree rooted at `root` into an independent frozen arena.
    pub fn freeze(&self, root: NodeId) -> Rc<NodeTree> {
        let mut out = NodeTree::new();
        copy_subtree(self, root, &mut out);
        Rc::new(out)
    }
}

/// Recursively copies a node and its descendants into `dst`, returning the new node id.
fn copy_subtree(src: &NodeTree, id: NodeId, dst: &mut NodeTree) -> NodeId {
    let data = src.nodes[id as usize];
    let dst_id = match data.value {
        ABSENT => dst.make_np0(data.opcode, data.position),
        val_id => {
            let val = src.values[val_id as usize].clone();
            dst.make_val(data.opcode, data.position, val)
        }
    };
    let count = data.child_len as usize;
    for i in 0..count {
        let child_raw = if count <= 3 {
            data.children[i]
        } else {
            src.extra[data.children[0] as usize][i]
        };
        let mapped = if child_raw == ABSENT {
            None
        } else {
            Some(copy_subtree(src, child_raw, dst))
        };
        dst.add_child(dst_id, mapped);
    }
    dst_id
}

/// Borrowed handle to an AST node inside a [`NodeTree`].
#[derive(Clone, Copy, Debug)]
pub struct NodeRef<'a> {
    tree: &'a NodeTree,
    id: NodeId,
}

impl<'a> NodeRef<'a> {
    #[inline(always)]
    fn data(self) -> &'a NodeData {
        &self.tree.nodes[self.id as usize]
    }

    /// The opcode of this node.
    #[inline(always)]
    pub fn opcode(self) -> i32 {
        self.data().opcode
    }

    /// The source position of this node in UTF-16 code units.
    #[inline(always)]
    pub fn position(self) -> i32 {
        self.data().position
    }

    /// The number of children this node holds.
    #[inline(always)]
    pub fn len(self) -> usize {
        self.data().child_len as usize
    }

    /// Whether this node holds no children.
    #[inline(always)]
    pub fn is_empty(self) -> bool {
        self.data().child_len == 0
    }

    /// Borrows the child at `index`, or `None` if absent or out of range.
    #[inline(always)]
    pub fn child(self, index: usize) -> Option<NodeRef<'a>> {
        let data = self.data();
        let len = data.child_len as usize;
        if index >= len {
            return None;
        }
        let raw = if len <= 3 {
            data.children[index]
        } else {
            self.tree.extra[data.children[0] as usize][index]
        };
        if raw == ABSENT {
            None
        } else {
            Some(NodeRef {
                tree: self.tree,
                id: raw,
            })
        }
    }

    /// Borrows the constant/symbol value attached to this node.
    #[inline(always)]
    pub fn value(self) -> Option<&'a Value> {
        let val = self.data().value;
        if val == ABSENT {
            None
        } else {
            Some(&self.tree.values[val as usize])
        }
    }

    /// Whether this node represents a folded or literal constant.
    #[inline(always)]
    pub fn is_const(self) -> bool {
        self.data().opcode == super::token::T_CONSTVAL
    }

    /// Clones this subtree into a standalone frozen [`NodeTree`].
    pub fn freeze(self) -> Rc<NodeTree> {
        self.tree.freeze(self.id)
    }
}

/// Widens a UTF-16 slice to `String` using a single-pass ASCII fast path.
#[inline]
pub(crate) fn utf16_to_string_fast(units: &[u16]) -> String {
    if units.is_empty() {
        return String::new();
    }
    if units.iter().all(|&unit| unit < 0x80) {
        let mut out = String::with_capacity(units.len());
        for &unit in units {
            out.push(unit as u8 as char);
        }
        return out;
    }
    String::from_utf16_lossy(units)
}

#[cfg(test)]
mod tests {
    use crate::vm::codegen::token;

    use super::NodeTree;

    /// The children of a node keep their place.
    ///
    /// Absent children occupy their own index slot (empty call arguments and
    /// empty array elements) while later children retain their offsets.
    #[test]
    fn the_children_keep_their_place() {
        let mut tree = NodeTree::new();
        let node = tree.make_np0(token::T_ARG, 0);
        assert!(tree.get(node).is_empty(), "a node holds no child at first");

        let sym = tree.make_np0(token::T_SYMBOL, 0);
        tree.add_child(node, None);
        tree.add_child(node, Some(sym));

        let view = tree.get(node);
        assert_eq!(view.len(), 2, "the absent child is a place of its own");
        assert!(view.child(0).is_none(), "the absent child keeps its place");
        assert_eq!(
            view.child(1).map(|child| child.opcode()),
            Some(token::T_SYMBOL),
            "the child after the absent one keeps its place"
        );
    }

    /// A node with more children than it holds inline keeps them all in order.
    #[test]
    fn a_node_with_many_children_keeps_them_in_order() {
        let mut tree = NodeTree::new();
        let node = tree.make_np0(token::T_INLINEARRAY, 0);
        let opcodes = [
            token::T_SYMBOL,
            token::T_THIS,
            token::T_GLOBAL,
            token::T_VOID,
            token::T_SUPER,
        ];
        for opcode in opcodes {
            let child = tree.make_np0(opcode, 0);
            tree.add_child(node, Some(child));
        }
        let view = tree.get(node);
        assert_eq!(view.len(), opcodes.len(), "every child is kept");
        for (index, opcode) in opcodes.into_iter().enumerate() {
            assert_eq!(
                view.child(index).map(|child| child.opcode()),
                Some(opcode),
                "the child at {index} is the one that was added there"
            );
        }
    }
}
