//! Sparse declaration-only virtual unions, shared by final semantic consumers.
use std::collections::{HashMap, HashSet};
use std::hash::Hash;

pub(crate) struct Class<K, T> {
    pub(crate) key: K,
    pub(crate) base: Option<K>,
    pub(crate) methods: Vec<(String, T)>,
}

pub(crate) struct Union<T> {
    pub(crate) class: usize,
    pub(crate) method: String,
    pub(crate) implementation: Option<T>,
    pub(crate) children: Vec<usize>,
    pub(crate) incomplete: bool,
}

pub(crate) struct Forest<K, T> {
    pub(crate) unions: Vec<Union<T>>,
    pub(crate) queries: HashMap<(K, String), usize>,
    #[cfg(test)]
    pub(crate) visits: usize,
}

/// Each method's declarations and requested receiver classes form a compressed
/// tree. A receiver reaches one shared union instead of enumerating descendants.
pub(crate) fn complete<K: Clone + Eq + Hash, T: Clone>(
    classes: &[Class<K, T>],
    queries: &HashSet<(K, String)>,
) -> Forest<K, T> {
    let by_key: HashMap<_, _> = classes
        .iter()
        .enumerate()
        .map(|(i, c)| (&c.key, i))
        .collect();
    let mut children = vec![Vec::new(); classes.len()];
    let mut roots = Vec::new();
    let mut incomplete = vec![false; classes.len()];
    for (i, class) in classes.iter().enumerate() {
        if let Some(&parent) = class.base.as_ref().and_then(|base| by_key.get(base)) {
            children[parent].push(i);
        } else {
            incomplete[i] = class.base.is_some();
            roots.push(i);
        }
    }
    let mut start = vec![None; classes.len()];
    let mut end = vec![0; classes.len()];
    let mut tick = 0;
    let mut work: Vec<_> = roots.into_iter().map(|i| (i, false)).collect();
    while let Some((i, exit)) = work.pop() {
        if exit {
            end[i] = tick;
        } else {
            start[i] = Some(tick);
            tick += 1;
            work.push((i, true));
            for &child in &children[i] {
                incomplete[child] |= incomplete[i];
                work.push((child, false));
            }
        }
    }
    let methods: HashSet<_> = queries.iter().map(|(_, method)| method.as_str()).collect();
    let mut relevant = HashMap::<&str, HashMap<usize, Option<&T>>>::new();
    for (i, class) in classes.iter().enumerate() {
        // Cyclic ancestry never reaches a root, so cannot issue a closed union.
        if start[i].is_none() {
            continue;
        }
        for (method, target) in &class.methods {
            if methods.contains(method.as_str()) {
                relevant.entry(method).or_default().insert(i, Some(target));
            }
        }
    }
    for (class, method) in queries {
        if let Some(&i) = by_key.get(class)
            && start[i].is_some()
        {
            relevant.entry(method).or_default().entry(i).or_default();
        }
    }
    let mut result = Forest {
        unions: Vec::new(),
        queries: HashMap::new(),
        #[cfg(test)]
        visits: classes.len(),
    };
    for (method, points) in relevant {
        let mut points: Vec<_> = points.into_iter().collect();
        points.sort_by_key(|(i, _)| start[*i]);
        let mut stack: Vec<(usize, usize, Option<&T>)> = Vec::new();
        for (class, own) in points {
            #[cfg(test)]
            {
                result.visits += 1;
            }
            while stack.last().is_some_and(|(parent, _, _)| {
                end[*parent] <= start[class].expect("reachable declaration has a traversal index")
            }) {
                stack.pop();
            }
            let inherited = own.or_else(|| stack.last().and_then(|(_, _, body)| *body));
            let index = result.unions.len();
            if let Some((_, parent, _)) = stack.last() {
                result.unions[*parent].children.push(index);
            }
            let key = (classes[class].key.clone(), method.to_owned());
            if queries.contains(&key) {
                result.queries.insert(key, index);
            }
            result.unions.push(Union {
                class,
                method: method.to_owned(),
                implementation: inherited.cloned(),
                children: Vec::new(),
                incomplete: incomplete[class] || inherited.is_none(),
            });
            stack.push((class, index, inherited));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_forest_keeps_incomplete_ancestry_unknown() {
        for base in [None, Some(0), Some(99)] {
            let classes = vec![Class {
                key: 0,
                base,
                methods: vec![("f".into(), 7)],
            }];
            let graph = complete(&classes, &HashSet::from([(0, "f".into())]));
            match base {
                None => assert!(!graph.unions[graph.queries[&(0, "f".into())]].incomplete),
                Some(0) => assert!(graph.queries.is_empty()),
                _ => assert!(graph.unions[graph.queries[&(0, "f".into())]].incomplete),
            }
        }
    }

    #[test]
    fn shared_forest_size_tracks_depth_and_fanout() {
        for chain in [true, false] {
            for count in [1, 8, 32, 128, 1024] {
                let classes: Vec<_> = (0..count)
                    .map(|i| Class {
                        key: i,
                        base: (i > 0).then(|| if chain { i - 1 } else { 0 }),
                        methods: if i == 0 {
                            vec![("f".into(), 7)]
                        } else {
                            vec![]
                        },
                    })
                    .collect();
                let queries = (0..count).map(|i| (i, "f".into())).collect();
                let graph = complete(&classes, &queries);
                assert_eq!(graph.visits, 2 * count);
                assert_eq!(graph.unions.len(), count);
                assert_eq!(
                    graph
                        .unions
                        .iter()
                        .map(|node| node.children.len())
                        .sum::<usize>(),
                    count - 1
                );
                assert!(
                    graph
                        .unions
                        .iter()
                        .all(|node| node.implementation == Some(7) && !node.incomplete)
                );
            }
        }
    }
}
