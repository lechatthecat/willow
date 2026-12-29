//! Share stateless return unions before replaying a published storage plan.
use super::*;
#[cfg(test)]
mod tests;

#[cfg(test)]
thread_local! {
    pub(crate) static DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static INPUT_WORK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static OUTPUT_SIZE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct Pure {
    parameters: Vec<usize>,
    named: Vec<Span>,
    plain: bool,
    panic: bool,
}

impl Pure {
    fn collect(body: &Program) -> Option<Self> {
        if !body.binding_stable
            || body.exits.is_empty()
            || !body.closures.is_empty()
            || !body.alternatives.is_empty()
            || !body.borrowed_parameters.is_empty()
            || !body.inferred_parameters.is_empty()
        {
            return None;
        }
        let mut pending: Vec<_> = body.exits.iter().map(|&id| (id, false)).collect();
        let mut panic = false;
        let mut frames = 0usize;
        for step in &body.steps {
            match step {
                Step::Eval(id) => pending.push((*id, false)),
                Step::Exit(_) => (),
                Step::Control(Boundary::Panic) => panic = true,
                Step::Control(Boundary::Enter) => frames += 1,
                Step::Control(Boundary::Leave) => frames = frames.checked_sub(1)?,
                Step::Control(
                    Boundary::Fork | Boundary::Arm | Boundary::Join | Boundary::Return,
                ) => (),
                _ => return None,
            }
        }
        if frames != 0 {
            return None;
        }
        // Check every evaluated dependency, including discarded results.
        // Cycles and unresolved nodes cannot certify a finite pure return.
        let mut state = vec![0u8; body.nodes.len()];
        while let Some((id, ready)) = pending.pop() {
            let node = body.nodes.get(id)?;
            if ready {
                state[id] = 2;
                continue;
            }
            match state[id] {
                2 => continue,
                1 => return None,
                _ => (),
            }
            state[id] = 1;
            pending.push((id, true));
            match node {
                Node::Parameter(_) | Node::Named(_) | Node::Plain => (),
                Node::Join(values) => pending.extend(values.iter().map(|&id| (id, false))),
                _ => return None,
            }
        }
        let mut parameters = HashSet::new();
        let mut named = HashSet::new();
        let mut plain = false;
        let mut pending = body.exits.clone();
        state.fill(0);
        while let Some(id) = pending.pop() {
            if std::mem::replace(&mut state[id], 1) != 0 {
                continue;
            }
            match &body.nodes[id] {
                Node::Parameter(slot) => {
                    parameters.insert(*slot);
                }
                Node::Named(span) => {
                    named.insert(*span);
                }
                Node::Plain => plain = true,
                Node::Join(values) => pending.extend(values),
                _ => return None,
            }
        }
        let mut parameters: Vec<_> = parameters.into_iter().collect();
        let mut named: Vec<_> = named.into_iter().collect();
        parameters.sort_unstable();
        named.sort_unstable();
        Some(Self {
            parameters,
            named,
            plain,
            panic,
        })
    }
}

pub(super) fn normalize(programs: &mut [Program]) {
    #[cfg(test)]
    if DISABLED.get() {
        return;
    }
    let pure: Vec<_> = programs.iter().map(Pure::collect).collect();
    for body in programs {
        #[cfg(test)]
        INPUT_WORK.set(INPUT_WORK.get() + size(body));
        if !body.nodes.iter().any(|node| matches!(node, Node::Call(callee, _) if pure.get(*callee).is_some_and(Option::is_some))) {
            continue;
        }
        let mut protected: HashSet<_> = body.closures.iter().map(|c| c.value).collect();
        for step in &body.steps {
            if let Step::Invoke(_, _, result, _) = step {
                protected.insert(*result);
            }
        }
        // Formal occurrences name the same incoming value. Evaluated loads,
        // rebinding cells and allocation sites retain their own node IDs.
        let mut parameters = HashMap::new();
        let aliases: Vec<_> = body
            .nodes
            .iter()
            .enumerate()
            .map(|(id, node)| {
                if let Node::Parameter(slot) = node
                    && !protected.contains(&id)
                {
                    *parameters.entry(*slot).or_insert(id)
                } else {
                    id
                }
            })
            .collect();
        let remap = |id: Id| aliases[id];
        for node in &mut body.nodes {
            node.remap(remap);
        }
        for step in &mut body.steps {
            step.remap(remap);
        }
        for exit in &mut body.exits {
            *exit = remap(*exit);
        }
        for closure in &mut body.closures {
            for capture in &mut closure.captures {
                *capture = remap(*capture);
            }
        }
        let mut unions = HashMap::new();
        let mut names = HashMap::new();
        let mut plain = None;
        let mut replaced = HashMap::new();
        body.steps.retain_mut(|step| {
            let Step::Eval(id) = *step else {
                return true;
            };
            if let Some(&panic) = replaced.get(&id) {
                if panic {
                    *step = Step::Control(Boundary::Panic);
                }
                return panic;
            }
            let Node::Call(callee, args) = &body.nodes[id] else {
                return true;
            };
            let Some(summary) = pure.get(*callee).and_then(Option::as_ref) else {
                return true;
            };
            if protected.contains(&id) {
                return true;
            }
            let Some(actuals) = summary
                .parameters
                .iter()
                .map(|slot| args.get(*slot).copied())
                .collect::<Option<Vec<_>>>()
            else {
                return true;
            };
            let key = (*callee, actuals);
            let root = *unions.entry(key).or_insert_with_key(|(_, actuals)| {
                let mut values = actuals.clone();
                for span in &summary.named {
                    values.push(*names.entry(*span).or_insert_with(|| {
                        let id = body.nodes.len();
                        body.nodes.push(Node::Named(*span));
                        id
                    }));
                }
                if summary.plain {
                    values.push(*plain.get_or_insert_with(|| {
                        let id = body.nodes.len();
                        body.nodes.push(Node::Plain);
                        id
                    }));
                }
                let root = body.nodes.len();
                body.nodes.push(Node::Join(values));
                root
            });
            body.nodes[id] = Node::Join(vec![root]);
            replaced.insert(id, summary.panic);
            if summary.panic {
                *step = Step::Control(Boundary::Panic);
                true
            } else {
                false
            }
        });
        body.compact(Vec::new());
        #[cfg(test)]
        OUTPUT_SIZE.set(OUTPUT_SIZE.get() + size(body));
    }
}

#[cfg(test)]
fn size(body: &Program) -> usize {
    let mut size = body.nodes.len() + body.steps.len();
    for node in &body.nodes {
        node.each(|_| size += 1);
    }
    for closure in &body.closures {
        size += 1 + closure.captures.len();
    }
    size
}
