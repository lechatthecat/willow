//! Share invalidation paths without copying every ancestor into every observer.
use super::*;
use std::ops::Range;

#[cfg(test)]
mod tests;

#[derive(Default)]
struct Node {
    users: Vec<usize>,
    calls: HashSet<usize>,
    dirty: usize,
}

#[derive(Default)]
pub(super) struct Watchers {
    epoch: usize,
    nodes: Vec<Node>,
    values: Vec<usize>,
    readers: HashMap<Role, Vec<usize>>,
    memory: Vec<usize>,
    edges: usize,
    subscriptions: usize,
    role_edges: usize,
}

pub(super) struct Certificate {
    nodes: Range<usize>,
    blocked: Vec<bool>,
}

impl Watchers {
    pub(super) fn next_epoch(&mut self) {
        self.epoch = self.epoch.checked_add(1).expect("ordered solve epoch");
    }

    fn fresh(&mut self) -> usize {
        let id = self.nodes.len();
        self.nodes.push(Node::default());
        id
    }

    fn value(&mut self, port: usize) -> usize {
        while self.values.len() <= port {
            let id = self.fresh();
            self.values.push(id);
        }
        self.values[port]
    }

    fn mark(
        &mut self,
        seeds: impl IntoIterator<Item = usize>,
        pending: &mut std::collections::BTreeSet<usize>,
    ) {
        let mut todo: Vec<_> = seeds.into_iter().collect();
        while let Some(id) = todo.pop() {
            work(1);
            let node = &mut self.nodes[id];
            if node.dirty == self.epoch {
                continue;
            }
            node.dirty = self.epoch;
            work(node.calls.len());
            pending.extend(&node.calls);
            todo.extend_from_slice(&node.users);
        }
    }

    fn edge(&mut self, from: usize, to: usize, pending: &mut std::collections::BTreeSet<usize>) {
        self.nodes[from].users.push(to);
        self.edges += 1;
        work(1);
        if self.nodes[from].dirty == self.epoch {
            self.mark([to], pending);
        }
    }

    pub(super) fn port(&mut self, port: usize, pending: &mut std::collections::BTreeSet<usize>) {
        if let Some(&id) = self.values.get(port) {
            self.mark([id], pending);
        }
    }

    pub(super) fn role(&mut self, role: &Role, pending: &mut std::collections::BTreeSet<usize>) {
        let seeds = if *role == Role::Any {
            self.memory.clone()
        } else {
            [role, &Role::Any]
                .into_iter()
                .filter_map(|role| self.readers.get(role))
                .flatten()
                .copied()
                .collect()
        };
        self.mark(seeds, pending);
    }

    pub(super) fn register(
        &mut self,
        deps: &Dependencies,
        graph: &Storage,
        changed: &Changes,
        ports: &HashSet<usize>,
        pending: &mut std::collections::BTreeSet<usize>,
    ) -> Certificate {
        debug_assert!(self.epoch > 0);
        if deps.ports > 0 {
            self.value(deps.ports - 1);
        }
        // Storage auxiliary numbers can overlap values allocated later.
        // Every solution gets a distinct range, reached from stable value ports.
        let start = self.nodes.len();
        self.nodes
            .resize_with(start + deps.incoming.len(), Node::default);
        let nodes = start..self.nodes.len();
        work(nodes.len());
        for (to, inputs) in deps.incoming.iter().enumerate() {
            for &from in inputs {
                self.edge(start + from, start + to, pending);
            }
        }
        for port in 0..deps.ports {
            self.edge(self.values[port], start + port, pending);
        }
        for (&port, roles) in &deps.selectors {
            let id = start + port;
            self.memory.push(id);
            for role in roles {
                self.readers.entry(role.clone()).or_default().push(id);
                self.role_edges += 1;
                work(1);
            }
        }
        // The original walk rejects any incomplete ancestor, even if a known
        // target also reaches the root. Compute that same restriction once.
        let mut blocked = vec![false; nodes.len()];
        let mut todo: Vec<_> = (0..nodes.len()).filter(|&i| graph.incomplete(i)).collect();
        while let Some(id) = todo.pop() {
            work(1);
            if std::mem::replace(&mut blocked[id], true) {
                continue;
            }
            todo.extend(
                self.nodes[start + id]
                    .users
                    .iter()
                    .map(|&user| user - start),
            );
        }
        for &port in ports {
            self.port(port, pending);
        }
        if changed.any {
            self.role(&Role::Any, pending);
        } else {
            for role in &changed.roles {
                self.role(role, pending);
            }
        }
        self.measure();
        Certificate { nodes, blocked }
    }

    pub(super) fn clean(&self, certificate: &Certificate, port: usize) -> bool {
        !certificate.blocked[port] && self.nodes[certificate.nodes.start + port].dirty != self.epoch
    }

    pub(super) fn subscribe(
        &mut self,
        certificate: &Certificate,
        port: usize,
        call: usize,
        pending: &mut std::collections::BTreeSet<usize>,
    ) {
        let node = &mut self.nodes[certificate.nodes.start + port];
        work(1);
        if node.calls.insert(call) {
            self.subscriptions += 1;
        }
        if node.dirty == self.epoch {
            pending.insert(call);
        }
        self.measure();
    }

    fn measure(&self) {
        #[cfg(test)]
        crate::semantic::array_method_effects::returns::order::CALLBACK_WATCH_STATE.with(|peak| {
            peak.set(peak.get().max(
                self.nodes.len()
                    + self.edges
                    + self.subscriptions
                    + self.values.len()
                    + self.memory.len()
                    + self.role_edges,
            ));
        });
    }
}

fn work(count: usize) {
    #[cfg(test)]
    crate::semantic::array_method_effects::returns::order::CALLBACK_DEPENDENCY_WORK
        .with(|work| work.set(work.get() + count));
    #[cfg(not(test))]
    let _ = count;
}
