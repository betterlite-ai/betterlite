const MAX_CHUNK: usize = 256_usize;
const SEED: u64 = 0x9e37_79b9_7f4a_7c15_u64;
#[derive(Clone, Copy)]
enum Side {
    Left,
    Right,
}
impl Side {
    const fn other(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
}
struct Node {
    chunk: Vec<char>,
    left: Option<usize>,
    right: Option<usize>,
    size: usize,
    priority: u64,
}
pub(super) struct TextRope {
    nodes: Vec<Node>,
    root: Option<usize>,
    pub(super) length: usize,
    rng: u64,
}
impl TextRope {
    pub(super) fn from_chars(chars: Vec<char>) -> Self {
        let capacity = chars.len().div_ceil(MAX_CHUNK);
        let mut rope = Self {
            nodes: Vec::with_capacity(capacity),
            root: None,
            length: chars.len(),
            rng: SEED,
        };
        for chunk in chars.chunks(MAX_CHUNK) {
            let index = rope.new_node(chunk.to_vec());
            let root = rope.root;
            let merged = rope.merge(root, Some(index));
            rope.root = merged;
        }
        rope
    }
    pub(super) fn insert(&mut self, index: usize, ch: char) -> Option<()> {
        if index > self.length {
            return None;
        }
        let updated = self.length.checked_add(1_usize)?;
        let root = self.root;
        let new_root = self.insert_subtree(root, index, ch)?;
        self.root = Some(new_root);
        self.length = updated;
        Some(())
    }
    pub(super) fn into_string(self) -> String {
        let mut text = String::with_capacity(self.length);
        let mut stack: Vec<usize> = Vec::new();
        let mut current = self.root;
        while current.is_some() || !stack.is_empty() {
            while let Some(index) = current {
                stack.push(index);
                current = self.nodes.get(index).and_then(|node| node.left);
            }
            let Some(index) = stack.pop() else {
                break;
            };
            if let Some(node) = self.nodes.get(index) {
                text.extend(node.chunk.iter().copied());
                current = node.right;
            } else {
                current = None;
            }
        }
        text
    }
    const fn next_priority(&mut self) -> u64 {
        let mut state = self.rng;
        state ^= state << 13_u32;
        state ^= state >> 7_u32;
        state ^= state << 17_u32;
        self.rng = state;
        state
    }
    fn new_node(&mut self, chunk: Vec<char>) -> usize {
        let size = chunk.len();
        let priority = self.next_priority();
        let index = self.nodes.len();
        self.nodes.push(Node {
            chunk,
            left: None,
            right: None,
            size,
            priority,
        });
        index
    }
    fn subtree_size(&self, index: Option<usize>) -> Option<usize> {
        match index {
            Some(node) => self.nodes.get(node).map(|entry| entry.size),
            None => Some(0_usize),
        }
    }
    fn update_size(&mut self, index: usize) -> Option<()> {
        let (left, right, chunk_length) = {
            let node = self.nodes.get(index)?;
            (node.left, node.right, node.chunk.len())
        };
        let left_size = self.subtree_size(left)?;
        let right_size = self.subtree_size(right)?;
        let size = left_size
            .checked_add(chunk_length)?
            .checked_add(right_size)?;
        self.nodes.get_mut(index)?.size = size;
        Some(())
    }
    fn merge(&mut self, left: Option<usize>, right: Option<usize>) -> Option<usize> {
        match (left, right) {
            (None, None) => None,
            (Some(node), None) | (None, Some(node)) => Some(node),
            (Some(left_root), Some(right_root)) => {
                let left_priority = self.nodes.get(left_root)?.priority;
                let right_priority = self.nodes.get(right_root)?.priority;
                if left_priority > right_priority {
                    let left_right = self.nodes.get(left_root)?.right;
                    let merged = self.merge(left_right, Some(right_root))?;
                    self.nodes.get_mut(left_root)?.right = Some(merged);
                    self.update_size(left_root)?;
                    Some(left_root)
                } else {
                    let right_left = self.nodes.get(right_root)?.left;
                    let merged = self.merge(Some(left_root), right_left)?;
                    self.nodes.get_mut(right_root)?.left = Some(merged);
                    self.update_size(right_root)?;
                    Some(right_root)
                }
            }
        }
    }
    fn child(&self, node_index: usize, side: Side) -> Option<usize> {
        let node = self.nodes.get(node_index)?;
        match side {
            Side::Left => node.left,
            Side::Right => node.right,
        }
    }
    fn set_child(&mut self, node_index: usize, side: Side, child: Option<usize>) -> Option<()> {
        let node = self.nodes.get_mut(node_index)?;
        match side {
            Side::Left => node.left = child,
            Side::Right => node.right = child,
        }
        Some(())
    }
    fn child_above(&self, child: Option<usize>, priority: u64) -> bool {
        child
            .and_then(|index| self.nodes.get(index))
            .is_some_and(|node| node.priority > priority)
    }
    fn rotate(&mut self, node_index: usize, side: Side) -> Option<usize> {
        let child_index = self.child(node_index, side)?;
        let moved = match side {
            Side::Left => self.nodes.get(child_index)?.right,
            Side::Right => self.nodes.get(child_index)?.left,
        };
        self.set_child(node_index, side, moved)?;
        self.update_size(node_index)?;
        self.set_child(child_index, side.other(), Some(node_index))?;
        self.update_size(child_index)?;
        Some(child_index)
    }
    fn restore(&mut self, node_index: usize) -> Option<usize> {
        let priority = self.nodes.get(node_index)?.priority;
        let left = self.child(node_index, Side::Left);
        if self.child_above(left, priority) {
            return self.rotate(node_index, Side::Left);
        }
        let right = self.child(node_index, Side::Right);
        if self.child_above(right, priority) {
            return self.rotate(node_index, Side::Right);
        }
        self.update_size(node_index)?;
        Some(node_index)
    }
    fn insert_chunk(&mut self, node_index: usize, offset: usize, ch: char) -> Option<bool> {
        let node = self.nodes.get_mut(node_index)?;
        if offset > node.chunk.len() {
            return None;
        }
        let updated_size = node.size.checked_add(1_usize)?;
        node.chunk.insert(offset, ch);
        if node.chunk.len() > MAX_CHUNK {
            return Some(true);
        }
        node.size = updated_size;
        Some(false)
    }
    fn split_node(&mut self, node_index: usize) -> Option<usize> {
        let (left_child, right_child, second_chunk) = {
            let node = self.nodes.get_mut(node_index)?;
            let half = node.chunk.len().div_euclid(2_usize);
            let second = node.chunk.split_off(half);
            let first_length = node.chunk.len();
            let left_child = node.left;
            let right_child = node.right;
            node.left = None;
            node.right = None;
            node.size = first_length;
            (left_child, right_child, second)
        };
        let second_index = self.new_node(second_chunk);
        let merged = self.merge(left_child, Some(node_index))?;
        let with_second = self.merge(Some(merged), Some(second_index))?;
        self.merge(Some(with_second), right_child)
    }
    fn insert_subtree(&mut self, root: Option<usize>, index: usize, ch: char) -> Option<usize> {
        let Some(node_index) = root else {
            if index != 0_usize {
                return None;
            }
            return Some(self.new_node(vec![ch]));
        };
        let (left, right, chunk_length, left_size) = {
            let node = self.nodes.get(node_index)?;
            let left_size = self.subtree_size(node.left)?;
            (node.left, node.right, node.chunk.len(), left_size)
        };
        if index < left_size {
            let new_left = self.insert_subtree(left, index, ch)?;
            self.nodes.get_mut(node_index)?.left = Some(new_left);
            return self.restore(node_index);
        }
        let after_chunk = left_size.checked_add(chunk_length)?;
        if index > after_chunk {
            let right_index = index.checked_sub(after_chunk)?;
            let new_right = self.insert_subtree(right, right_index, ch)?;
            self.nodes.get_mut(node_index)?.right = Some(new_right);
            return self.restore(node_index);
        }
        let offset = index.checked_sub(left_size)?;
        if self.insert_chunk(node_index, offset, ch)? {
            self.split_node(node_index)
        } else {
            Some(node_index)
        }
    }
}
