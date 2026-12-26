//! Two-level order maintenance. Components name stable slots; repairing an
//! interval permutes those slots without changing unrelated labels.
//! Top-level tag ranges use the sparse-range relabeling method of Bender et al.,
//! https://erikdemaine.org/papers/DietzSleator_ESA2002/ . Small bottom lists absorb
//! insertions between top-level splits. Queries compare two fixed-size tags.

#[derive(Default)]
pub(super) struct ComponentOrder {
    pub nodes: im::Vector<OrderNode>,
    pub groups: im::Vector<Group>,
    pub locations: im::Vector<usize>,
    first: Option<usize>,
    #[cfg(test)]
    work: std::sync::atomic::AtomicUsize,
}

#[cfg_attr(not(test), derive(Clone))]
pub(super) struct OrderNode {
    group: usize,
    tag: u128,
    next: Option<usize>,
}

#[cfg_attr(not(test), derive(Clone))]
pub(super) struct Group {
    tag: u128,
    previous: Option<usize>,
    next: Option<usize>,
    first: usize,
    len: usize,
}

// Count payload copies, separately from algorithmic visits, so snapshot tests
// detect accidental whole-inventory copies even when the edited cone is tiny.
#[cfg(test)]
thread_local! {
    static COPIED_RECORDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
impl Clone for OrderNode {
    fn clone(&self) -> Self {
        COPIED_RECORDS.with(|count| count.set(count.get() + 1));
        Self {
            group: self.group,
            tag: self.tag,
            next: self.next,
        }
    }
}

#[cfg(test)]
impl Clone for Group {
    fn clone(&self) -> Self {
        COPIED_RECORDS.with(|count| count.set(count.get() + 1));
        Self {
            tag: self.tag,
            previous: self.previous,
            next: self.next,
            first: self.first,
            len: self.len,
        }
    }
}

impl Clone for ComponentOrder {
    fn clone(&self) -> Self {
        Self {
            nodes: self.nodes.clone(),
            groups: self.groups.clone(),
            locations: self.locations.clone(),
            first: self.first,
            #[cfg(test)]
            work: std::sync::atomic::AtomicUsize::new(self.work()),
        }
    }
}

impl ComponentOrder {
    fn record_work(&self) {
        #[cfg(test)]
        self.work.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn work(&self) -> usize {
        #[cfg(test)]
        {
            self.work.load(std::sync::atomic::Ordering::Relaxed)
        }
        #[cfg(not(test))]
        {
            0
        }
    }

    pub fn from_sequence(sequence: &[usize]) -> Self {
        let mut order = Self::default();
        let count = sequence.len();
        if count == 0 {
            return order;
        }
        // Bulk construction needs no midpoint insertions or relabeling.
        // Leave each group half full for subsequent incremental insertions.
        let width = (usize::BITS - count.leading_zeros()).max(4) as usize;
        let groups = count.div_ceil(width);
        let group_step = u128::MAX / (groups as u128 + 1);
        let mut locations = vec![0; count];
        let mut nodes = Vec::with_capacity(count);
        let mut rows = Vec::with_capacity(groups);
        for group in 0..groups {
            let first = group * width;
            let len = width.min(count - first);
            let node_step = u128::MAX / (len as u128 + 1);
            rows.push(Group {
                tag: group_step * (group as u128 + 1),
                previous: group.checked_sub(1),
                next: (group + 1 < groups).then_some(group + 1),
                first,
                len,
            });
            for offset in 0..len {
                let slot = first + offset;
                nodes.push(OrderNode {
                    group,
                    tag: node_step * (offset as u128 + 1),
                    next: (slot + 1 < count).then_some(slot + 1),
                });
                locations[sequence[slot]] = slot;
                order.record_work();
            }
        }
        order.nodes = nodes.into_iter().collect();
        order.groups = rows.into_iter().collect();
        order.locations = locations.into_iter().collect();
        order.first = Some(0);
        order
    }

    pub fn sequence(&self) -> Vec<usize> {
        let mut owners = vec![0; self.nodes.len()];
        for (component, &slot) in self.locations.iter().enumerate() {
            owners[slot] = component;
        }
        let mut result = Vec::with_capacity(self.nodes.len());
        let mut next = self.first;
        while let Some(slot) = next {
            result.push(owners[slot]);
            next = self.nodes[slot].next;
        }
        result
    }

    pub fn position(&self, component: usize) -> (u128, u128) {
        self.record_work();
        let node = &self.nodes[self.locations[component]];
        (self.groups[node.group].tag, node.tag)
    }

    /// Stable node IDs are also the IDs assigned to newly inserted components.
    pub fn insert_after(&mut self, previous: Option<usize>) -> usize {
        let previous = previous.map(|id| self.locations[id]);
        let next = previous.map_or(self.first, |id| self.nodes[id].next);
        let id = self.nodes.len();
        let group = previous.or(next).map_or(0, |node| self.nodes[node].group);
        if self.groups.is_empty() {
            self.groups.push_back(Group {
                tag: u128::MAX / 2,
                previous: None,
                next: None,
                first: id,
                len: 0,
            });
        }
        let low = previous
            .filter(|&node| self.nodes[node].group == group)
            .map_or(0, |node| self.nodes[node].tag);
        let high = next
            .filter(|&node| self.nodes[node].group == group)
            .map_or(u128::MAX, |node| self.nodes[node].tag);
        self.nodes.push_back(OrderNode {
            group,
            tag: low + (high - low) / 2,
            next,
        });
        self.locations.push_back(id);
        if let Some(previous) = previous {
            self.nodes[previous].next = Some(id);
        } else {
            self.first = Some(id);
            self.groups[group].first = id;
        }
        self.groups[group].len += 1;
        self.record_work();
        // Each split leaves Θ(log n) nodes on either side. The tag universe
        // has two machine words, enough for all addressable nodes/groups.
        let capacity = 2 * (usize::BITS - self.nodes.len().leading_zeros()).max(4) as usize;
        if self.groups[group].len > capacity {
            self.split(group);
        } else if high - low <= 1 {
            self.relabel_nodes(group);
        }
        id
    }

    fn relabel_nodes(&mut self, group: usize) {
        let count = self.groups[group].len;
        let step = u128::MAX / (count as u128 + 1);
        let mut node = self.groups[group].first;
        for i in 1..=count {
            self.nodes[node].tag = step * i as u128;
            self.nodes[node].group = group;
            self.record_work();
            if i != count {
                node = self.nodes[node].next.expect("group member");
            }
        }
    }

    fn split(&mut self, group: usize) {
        let left_len = self.groups[group].len / 2;
        let mut first = self.groups[group].first;
        for _ in 0..left_len {
            first = self.nodes[first].next.expect("split member");
            self.record_work();
        }
        let next = self.groups[group].next;
        let low = self.groups[group].tag;
        let high = next.map_or(u128::MAX, |next| self.groups[next].tag);
        let new = self.groups.len();
        self.groups.push_back(Group {
            tag: low + (high - low) / 2,
            previous: Some(group),
            next,
            first,
            len: self.groups[group].len - left_len,
        });
        self.groups[group].len = left_len;
        self.groups[group].next = Some(new);
        if let Some(next) = next {
            self.groups[next].previous = Some(new);
        }
        self.relabel_nodes(group);
        self.relabel_nodes(new);
        if high - low <= 1 {
            self.relabel_groups(new);
        }
    }

    /// Expand aligned tag ranges until their population is at most the square
    /// root of their capacity (threshold T = sqrt(2)). Each exhausted child
    /// requires a proportional number of insertions before its parent needs
    /// relabeling again. A top-level insertion costs O(log n) amortized and
    /// occurs only after Θ(log n) bottom-level insertions.
    fn relabel_groups(&mut self, inserted: usize) {
        let anchor = self.groups[inserted].tag;
        for bits in 1..=128 {
            let mask = if bits == 128 {
                u128::MAX
            } else {
                (1_u128 << bits) - 1
            };
            let low = anchor & !mask;
            let high = anchor | mask;
            let mut first = inserted;
            let mut count = 1;
            while let Some(previous) = self.groups[first].previous {
                self.record_work();
                if self.groups[previous].tag < low {
                    break;
                }
                first = previous;
                count += 1;
            }
            let mut last = inserted;
            while let Some(next) = self.groups[last].next {
                self.record_work();
                if self.groups[next].tag > high {
                    break;
                }
                last = next;
                count += 1;
            }
            let capacity = if bits == 128 {
                1_u128 << 64
            } else {
                (1_u128 << bits).isqrt()
            };
            if count as u128 > capacity {
                continue;
            }
            let step = mask / (count as u128 + 1);
            if step == 0 {
                continue;
            }
            let mut group = first;
            for i in 1..=count {
                self.groups[group].tag = low + step * i as u128;
                self.record_work();
                if i != count {
                    group = self.groups[group].next.expect("relabel group");
                }
            }
            return;
        }
        unreachable!("tag universe exceeds addressable group count")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_order_construction_is_linear_and_preserves_permutations() {
        for size in [0_usize, 1, 8, 32, 128, 512, 4096] {
            let sequence: Vec<_> = (0..size).rev().collect();
            let mut order = ComponentOrder::from_sequence(&sequence);
            assert_eq!(order.work(), size);
            assert_eq!(order.sequence(), sequence);
            for pair in sequence.windows(2) {
                assert!(order.position(pair[0]) < order.position(pair[1]));
            }
            let previous = sequence.get(size / 2).copied();
            let inserted = order.insert_after(previous);
            assert_eq!(inserted, size);
            let mut expected = sequence;
            let position = previous.map_or(0, |_| size / 2 + 1);
            expected.insert(position, inserted);
            assert_eq!(order.sequence(), expected);
        }
    }

    #[test]
    fn candidate_order_edits_copy_only_touched_chunks() {
        for size in [1024, 4096, 16384] {
            let accepted = ComponentOrder::from_sequence(&(0..size).collect::<Vec<_>>());
            COPIED_RECORDS.with(|count| count.set(0));
            let mut candidate = accepted.clone();
            // Persistent roots clone without copying the retained payloads.
            assert_eq!(COPIED_RECORDS.with(|count| count.get()), 0);
            let inserted = candidate.insert_after(Some(size / 2));
            let copied = COPIED_RECORDS.with(|count| count.get());
            assert!(copied <= 512, "size={size} copied={copied}");
            assert!(candidate.position(size / 2) < candidate.position(inserted));
            assert!(candidate.position(inserted) < candidate.position(size / 2 + 1));
            assert_eq!(accepted.nodes.len(), size);
            for component in 0..size {
                assert_eq!(accepted.locations[component], component);
                if component != 0 {
                    assert!(accepted.position(component - 1) < accepted.position(component));
                }
            }
            println!("candidate order size={size} copied_records={copied}");
        }
    }

    #[test]
    fn order_labels_survive_adverse_splits_and_range_relabeling() {
        for size in [1024_usize, 4096, 16384] {
            for mode in 0..4 {
                let mut order = ComponentOrder::default();
                let mut expected = Vec::new();
                let mut random = 17_u64;
                for id in 0..size {
                    random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
                    let position = match mode {
                        0 => 0,
                        1 => id,
                        2 => usize::from(id != 0),
                        _ => random as usize % (id + 1),
                    };
                    let previous = position.checked_sub(1).map(|i| expected[i]);
                    assert_eq!(order.insert_after(previous), id);
                    expected.insert(position, id);
                }
                let work = order.work();
                for pair in expected.windows(2) {
                    assert!(
                        order.position(pair[0]) < order.position(pair[1]),
                        "size={size} mode={mode} pair={pair:?}"
                    );
                }
                assert_eq!(order.work() - work, 2 * (size - 1));
                assert!(work <= 128 * size, "size={size} mode={mode} work={work}");
                assert!(order.groups.len() <= 4 * size / size.ilog2() as usize + 1);
                println!(
                    "order size={size} mode={mode} work={work} groups={}",
                    order.groups.len()
                );
            }
        }
    }
}
