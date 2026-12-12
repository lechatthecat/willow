//! Live native identity tables. Unlike an indexed arena, releasing a large
//! peak does not retain O(peak) tombstones. Slot bits wrap only with a new
//! generation; exhausted generations are rejected, never reused.
use super::{Token, key};
use std::collections::HashMap;
use willow_abi::callback::Status;

pub(super) fn compact<T>(values: &mut HashMap<u64, T>) {
    if values.capacity() > 8 && values.len() < values.capacity() / 4 {
        values.shrink_to(values.len().saturating_mul(2));
    }
}
pub(super) struct Slots<T> {
    values: HashMap<u64, T>,
    pub(super) next: u64,
    #[cfg(test)]
    operations: std::sync::atomic::AtomicUsize,
}
impl<T> Default for Slots<T> {
    fn default() -> Self {
        Self {
            values: HashMap::new(),
            next: 1 << 32,
            #[cfg(test)]
            operations: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}
impl<T> Slots<T> {
    fn observe(&self) {
        #[cfg(test)]
        self.operations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(test)]
    pub fn operations(&self) -> usize {
        self.operations.load(std::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(test)]
    pub fn capacity(&self) -> usize {
        self.values.capacity()
    }
    pub fn len(&self) -> usize {
        self.values.len()
    }
    pub fn insert(&mut self, value: T) -> Result<Token, Status> {
        self.observe();
        let identity = self.next;
        self.next = self.next.checked_add(1).ok_or(Status::ResourceExhausted)?;
        self.values.insert(identity, value);
        Ok(Token {
            slot: identity as u32,
            generation: (identity >> 32) as u32,
        })
    }
    pub fn get_mut(&mut self, id: Token) -> Option<&mut T> {
        self.observe();
        self.values.get_mut(&key(id))
    }
    pub fn remove(&mut self, id: Token) -> Option<T> {
        self.observe();
        let value = self.values.remove(&key(id));
        compact(&mut self.values);
        value
    }
}
struct Node<T> {
    value: T,
    previous: Option<Token>,
    next: Option<Token>,
}
pub(super) struct Queue<T> {
    nodes: Slots<Node<T>>,
    head: Option<Token>,
    tail: Option<Token>,
    capacity: usize,
}
impl<T> Queue<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            nodes: Slots::default(),
            head: None,
            tail: None,
            capacity,
        }
    }
    #[cfg(test)]
    pub fn operations(&self) -> usize {
        self.nodes.operations()
    }
    #[cfg(test)]
    pub fn capacity(&self) -> usize {
        self.nodes.capacity()
    }
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }
    pub fn push(&mut self, value: T) -> Result<Token, Status> {
        if self.nodes.len() == self.capacity {
            return Err(Status::ResourceExhausted);
        }
        let id = self.nodes.insert(Node {
            value,
            previous: self.tail,
            next: None,
        })?;
        if let Some(tail) = self.tail {
            self.nodes.get_mut(tail).expect("live queue tail").next = Some(id);
        } else {
            self.head = Some(id);
        }
        self.tail = Some(id);
        Ok(id)
    }
    pub fn remove(&mut self, id: Token) -> Option<T> {
        let node = self.nodes.remove(id)?;
        if let Some(previous) = node.previous {
            self.nodes.get_mut(previous).expect("live predecessor").next = node.next;
        } else {
            self.head = node.next;
        }
        if let Some(next) = node.next {
            self.nodes.get_mut(next).expect("live successor").previous = node.previous;
        } else {
            self.tail = node.previous;
        }
        Some(node.value)
    }
    pub fn get_mut(&mut self, id: Token) -> Option<&mut T> {
        self.nodes.get_mut(id).map(|node| &mut node.value)
    }
    pub fn pop(&mut self) -> Option<T> {
        self.remove(self.head?)
    }
}
