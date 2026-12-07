use willow_abi::callback::{Status, Token};

struct Slot<T> {
    generation: u32,
    value: Option<T>,
    next: Option<u32>,
}

/// Reuse is constant time; an exhausted generation is never recycled.
pub(super) struct Slots<T> {
    slots: Vec<Slot<T>>,
    free: Option<u32>,
    pub len: usize,
    #[cfg(test)]
    pub fail_next_insert: bool,
    #[cfg(test)]
    operations: std::sync::atomic::AtomicUsize,
}

impl<T> Default for Slots<T> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            free: None,
            len: 0,
            #[cfg(test)]
            fail_next_insert: false,
            #[cfg(test)]
            operations: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl<T> Slots<T> {
    #[inline]
    fn observe(&self) {
        #[cfg(test)]
        self.operations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(test)]
    pub fn operations(&self) -> usize {
        self.operations.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn insert(&mut self, value: T) -> Result<Token, Status> {
        self.observe();
        #[cfg(test)]
        if std::mem::take(&mut self.fail_next_insert) {
            return Err(Status::ResourceExhausted);
        }
        let slot = if let Some(index) = self.free {
            let slot = &mut self.slots[index as usize];
            self.free = slot.next.take();
            slot.value = Some(value);
            index
        } else {
            let index = u32::try_from(self.slots.len()).map_err(|_| Status::ResourceExhausted)?;
            self.slots
                .try_reserve(1)
                .map_err(|_| Status::ResourceExhausted)?;
            self.slots.push(Slot {
                generation: 1,
                value: Some(value),
                next: None,
            });
            index
        };
        self.len += 1;
        Ok(Token {
            slot,
            generation: self.slots[slot as usize].generation,
        })
    }

    pub fn get(&self, id: Token) -> Option<&T> {
        self.observe();
        self.slots
            .get(id.slot as usize)
            .filter(|s| s.generation == id.generation)?
            .value
            .as_ref()
    }

    pub fn get_mut(&mut self, id: Token) -> Option<&mut T> {
        self.observe();
        self.slots
            .get_mut(id.slot as usize)
            .filter(|s| s.generation == id.generation)?
            .value
            .as_mut()
    }

    pub fn remove(&mut self, id: Token) -> Option<T> {
        self.observe();
        let slot = self
            .slots
            .get_mut(id.slot as usize)
            .filter(|s| s.generation == id.generation)?;
        let value = slot.value.take()?;
        self.len -= 1;
        if let Some(next) = slot.generation.checked_add(1) {
            slot.generation = next;
            slot.next = self.free;
            self.free = Some(id.slot);
        }
        Some(value)
    }

    #[cfg(test)]
    pub fn exhaust_generation(&mut self, id: Token) -> Token {
        self.slots[id.slot as usize].generation = u32::MAX;
        Token {
            generation: u32::MAX,
            ..id
        }
    }
}

struct Node<T> {
    value: T,
    previous: Option<Token>,
    next: Option<Token>,
}

/// Intrusive FIFO permits prompt O(1) queued cancellation without tombstones.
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
    pub fn len(&self) -> usize {
        self.nodes.len
    }
    pub fn full(&self) -> bool {
        self.len() >= self.capacity
    }

    pub fn push(&mut self, value: T) -> Result<Token, Status> {
        if self.full() {
            return Err(Status::QueueFull);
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
            self.nodes
                .get_mut(previous)
                .expect("live previous node")
                .next = node.next;
        } else {
            self.head = node.next;
        }
        if let Some(next) = node.next {
            self.nodes.get_mut(next).expect("live next node").previous = node.previous;
        } else {
            self.tail = node.previous;
        }
        Some(node.value)
    }

    pub fn pop(&mut self) -> Option<T> {
        self.remove(self.head?)
    }
}
