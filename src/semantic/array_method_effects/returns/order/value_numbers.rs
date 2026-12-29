use super::*;

impl ScalarNumbers {
    pub(super) fn agreement(&self, key: Subscript) -> Option<Subscript> {
        let Subscript::Operation(i) = key else {
            return None;
        };
        self.agreements.get(&i).copied()
    }

    pub(super) fn apply(
        &mut self,
        op: Operator,
        a: Option<Subscript>,
        b: Option<Subscript>,
    ) -> Option<Subscript> {
        if op == Operator::Choice
            && let Some(k) = b.and_then(|k| self.agreement(k))
        {
            return Some(k);
        }
        #[cfg(test)]
        storage::measure(|m| m.operands += 2);
        let args = [a?, b?];
        let next = self.interned.len();
        let id = *self.interned.entry((op, args)).or_insert(next);
        // Keep the complete pattern and guard key until every arm has
        // contributed. A disagreement cannot be undone by a later arm.
        let [left, right] = args;
        let common = match op {
            Operator::Branches if left == right => Some(left),
            Operator::PatternBody => Some(right),
            Operator::MatchArm if left == Subscript::Constructor => self.agreement(right),
            Operator::MatchArm => self
                .agreement(left)
                .filter(|&v| self.agreement(right) == Some(v)),
            _ => None,
        };
        if let Some(v) = common {
            self.agreements.insert(id, v);
        }
        Some(Subscript::Operation(id))
    }

    pub(super) fn number(
        &mut self,
        key: Subscript,
        keys: &Subscripts,
        numbers: &[Id],
    ) -> Subscript {
        if let Subscript::Operation(root) = key {
            self.pending.push(root);
        }
        while let Some(&id) = self.pending.last() {
            if !self.resolved.contains_key(&id) {
                let (op, args) = keys.operations[id];
                if let Some(child) = args.iter().find_map(|a| match a {
                    Subscript::Operation(i) if !self.resolved.contains_key(i) => Some(*i),
                    _ => None,
                }) {
                    self.pending.push(child);
                    continue;
                }
                // Only the receiver of a resolved observation can use
                // content equality. Store arguments retain their identities.
                let [receiver, rhs] = args;
                let lhs = if op == Operator::Argument {
                    self.receiver(receiver, Some(keys))
                } else {
                    None
                };
                let args = [
                    lhs.unwrap_or_else(|| self.canonical(receiver, numbers)),
                    self.canonical(rhs, numbers),
                ];
                let k = self
                    .apply(op, Some(args[0]), Some(args[1]))
                    .expect("both operands are known");
                self.resolved.insert(id, k);
            }
            self.pending.pop();
        }
        self.canonical(key, numbers)
    }

    pub(super) fn write<'a>(
        &mut self,
        (base, role, value, at): (Id, &'a Role, Id, Option<Span>),
        indices: Option<&Subscripts>,
        numbers: &[Id],
    ) -> Transition<'a> {
        let [index, scalar] = indices
            .and_then(|keys| {
                let operands = keys.writes.get(&at?)?;
                Some(operands.map(|v| v.map(|k| self.number(k, keys, numbers))))
            })
            .unwrap_or_default();
        let value = scalar.unwrap_or_else(|| self.canonical(Subscript::Value(value), numbers));
        Transition::Write(
            numbers[base],
            role,
            value,
            at.is_some_and(|span| !indices.is_some_and(|keys| keys.local.contains(&span))),
            index,
        )
    }

    pub(super) fn receiver(
        &self,
        operand: Subscript,
        keys: Option<&Subscripts>,
    ) -> Option<Subscript> {
        let id = match operand {
            Subscript::Value(id) | Subscript::Observation(id) | Subscript::Evaluation(_, id) => id,
            Subscript::Operation(i) => *keys?.choices.get(&i)?,
            _ => return None,
        };
        self.observation(id).map(Subscript::Value)
    }

    pub(super) fn observation(&self, id: Id) -> Option<Id> {
        let &(number, saved) = self.observations.get(&id)?;
        saved.is_none_or(|v| v == self.mutation).then_some(number)
    }

    pub(super) fn canonical(&self, key: Subscript, numbers: &[Id]) -> Subscript {
        match key {
            Subscript::Value(v) => self
                .forwarded
                .get(&v)
                .copied()
                .unwrap_or(Subscript::Value(numbers[v])),
            Subscript::Observation(v) if self.forwarded.contains_key(&v) => self.forwarded[&v],
            // A mutable temporary may itself be installed, including
            // through a conditional expression. Only a reader can use
            // its versioned contents in place of its lexical identity.
            Subscript::Observation(v) => match self.observations.get(&v) {
                Some(&(number, None)) => Subscript::Value(number),
                _ => key,
            },
            Subscript::Operation(i) => self.resolved[&i],
            _ => key,
        }
    }
}

impl Evaluation {
    pub(super) fn new(key: Application) -> Self {
        Self {
            memory: key.2,
            key,
            saved: Vec::new(),
            branches: Vec::new(),
        }
    }
    pub(super) fn get(&self, v: Operand) -> Option<Subscript> {
        match v {
            Operand::Input(i) => self.key.1.get(i).copied().flatten(),
            Operand::Saved(i) => self.saved[i],
            Operand::Constant(k) => Some(k),
            Operand::Unknown => None,
        }
    }
}

impl<'a> ReadNumbers<'a> {
    pub(super) fn next_number(&self) -> Id {
        usize::MAX
            - self.loads.len()
            - self.reads.len()
            - self.contents.len()
            - self.initializers.len()
            - self.updates.len()
    }

    // Number a callee's access using the same versioned loads as inline
    // code. Synthetic numbers never become replay node IDs or dominators.
    pub(super) fn load(
        &mut self,
        source: Id,
        role: &'a Role,
        index: Option<Subscript>,
        memory: Id,
    ) -> Id {
        let next = self.next_number();
        self.loads
            .entry((source, role, index, memory))
            .or_insert((next, false))
            .0
    }

    pub(super) fn read(
        &mut self,
        method: (ReadOwner, usize),
        operands: Subscript,
        version: Id,
        site: Option<Id>,
    ) -> Id {
        let next = site.unwrap_or_else(|| self.next_number());
        *self
            .reads
            .entry((method, operands, version))
            .or_insert(next)
    }

    pub(super) fn invoke(
        &mut self,
        (id, f, args): (Id, Id, &[Id]),
        keys: Option<&Subscripts>,
        numbers: &mut [Id],
        memory: Id,
        transfers: &mut TransferNumbers<'a>,
    ) -> Option<Id> {
        let (f, args) = keys
            .and_then(|k| k.projected.get(&id))
            .map_or((f, args), |(target, bindings)| {
                (*target, bindings.as_slice())
            });
        let frame = &self.frames[f];
        frame.summary.as_ref()?;
        // Observations can use content equality for a scalar reader or
        // the initial contents of another fresh producer. Executable calls
        // and writes to input storage always retain the storage bindings.
        let mut inputs: Vec<_> = args
            .iter()
            .map(|&v| (v > PLAIN).then_some(Subscript::Value(v)))
            .collect();
        if let Some(keys) = keys {
            if frame.reads_only
                && matches!(
                    keys.loads.get(&id),
                    Some(ScalarLoad::Read {
                        index_use: true,
                        ..
                    })
                )
            {
                // A separate index evaluation keeps its own failure edge.
                return None;
            }
            if let Some(actuals) = keys.actuals.get(&id) {
                for &(i, k) in actuals {
                    if let Some(slot) = inputs.get_mut(i) {
                        *slot = Some(k);
                    }
                }
            }
        }
        for k in inputs.iter_mut().flatten() {
            if (frame.deterministic || frame.contents)
                && let Some(content) = self.scalars.receiver(*k, keys)
            {
                *k = content;
            } else {
                *k = match keys {
                    Some(keys) => self.scalars.number(*k, keys, numbers),
                    None => self.scalars.canonical(*k, numbers),
                };
            }
        }
        let key = (f, inputs, memory);
        if frame.contents {
            // A freshly allocated result has reproducible initial contents,
            // but its allocation is unique to this execution. Only scalar
            // observations can consult this number, never a storage operand.
            if key.1.iter().all(Option::is_some) {
                let next = self.next_number();
                let first = *self.contents.entry(key).or_insert(next);
                self.scalars
                    .observations
                    .insert(id, (first, Some(self.scalars.mutation)));
            }
            return Some(memory);
        }
        let (after, result) = self.evaluate(key, transfers)?;
        if let Some(k) = result {
            if let Subscript::Value(v) = k {
                numbers[id] = v;
            }
            self.scalars.forwarded.insert(id, k);
        }
        Some(after)
    }

    // Interpret shared frames using a stack of bindings. Cache successes
    // and failed proofs. Control and unwind always stay in the replay plan.
    pub(super) fn evaluate(
        &mut self,
        key: Application,
        transfers: &mut TransferNumbers<'a>,
    ) -> Outcome {
        if let Some(&out) = self.applications.get(&key) {
            return out;
        }
        let mut stack = Vec::new();
        let mut frame = Evaluation::new(key);
        let mut work = self.frames[frame.key.0].edges;
        loop {
            let plan = self.frames[frame.key.0].summary.as_ref()?;
            let mut failed = false;
            while let Some(op) = plan.ops.get(frame.saved.len()) {
                #[cfg(test)]
                {
                    self.work += 1;
                }
                if let Operation::Call(f, args) = op {
                    let child = (
                        *f,
                        args.iter().map(|&v| frame.get(v)).collect(),
                        frame.memory,
                    );
                    match self.applications.get(&child) {
                        None => {
                            // Each source edge can justify a new binding. A
                            // compact DAG may also denote exponentially many
                            // serial executions. Keep their original call
                            // identities when a proof needs more expansion.
                            let Some(left) = work.checked_sub(1) else {
                                let root = stack.into_iter().next().unwrap_or(frame);
                                self.applications.insert(root.key, None);
                                return None;
                            };
                            work = left;
                            stack.push(frame);
                            frame = Evaluation::new(child);
                            break;
                        }
                        Some(Some((memory, value))) => {
                            frame.memory = *memory;
                            frame.saved.push(*value);
                        }
                        Some(None) if self.frames[*f].reads_only => frame.saved.push(None),
                        Some(None) => {
                            failed = true;
                            break;
                        }
                    }
                } else {
                    match self.operation(op, &mut frame, transfers) {
                        Some(v) => frame.saved.push(v),
                        None => {
                            failed = true;
                            break;
                        }
                    }
                }
            }
            if !failed && frame.saved.len() != plan.ops.len() {
                continue;
            }
            let out = if failed {
                None
            } else {
                let value = plan
                    .results
                    .first()
                    .and_then(|&v| frame.get(v))
                    .filter(|&k| plan.results.iter().all(|&v| frame.get(v) == Some(k)));
                // Prefer an exact expression. Otherwise use the whole
                // application as a scalar value number. The original
                // declaration identifies the control function, all actuals
                // and the entry version identify its inputs. Never export
                // this number as a storage alias or executable call.
                let value = value.or_else(|| {
                    (self.frames[frame.key.0].deterministic
                        && frame.key.1.iter().all(Option::is_some))
                    .then_some(Subscript::Application(self.applications.len()))
                });
                Some((frame.memory, value))
            };
            self.applications.insert(frame.key, out);
            let Some(parent) = stack.pop() else {
                return out;
            };
            frame = parent;
        }
    }

    pub(super) fn operation(
        &mut self,
        op: &'a Operation,
        frame: &mut Evaluation,
        transfers: &mut TransferNumbers<'a>,
    ) -> Option<Option<Subscript>> {
        match *op {
            Operation::Load(base, ref role, index) => {
                let Some(Subscript::Value(base)) = frame.get(base) else {
                    return Some(None);
                };
                let index = if let Some(v) = index {
                    let Some(k) = frame.get(v) else {
                        return Some(None);
                    };
                    Some(k)
                } else {
                    None
                };
                return Some(Some(Subscript::Value(self.load(
                    base,
                    role,
                    index,
                    frame.memory,
                ))));
            }
            Operation::Text(ref text) => {
                // Text numbers are local to a body. Import once into the
                // caller's namespace, keeping disjoint foreign IDs.
                let next = usize::MAX - self.imported_text.len();
                let id = *self.imported_text.entry(text.as_str()).or_insert_with(|| {
                    self.local_text
                        .and_then(|m| m.get(text))
                        .copied()
                        .unwrap_or(next)
                });
                return Some(Some(Subscript::Text(id)));
            }
            Operation::Read(owner, name, inputs) => {
                let (Some(Subscript::Text(name)), Some(inputs)) =
                    (frame.get(name), frame.get(inputs))
                else {
                    return Some(None);
                };
                return Some(Some(Subscript::Value(self.read(
                    (owner, name),
                    inputs,
                    frame.memory,
                    None,
                ))));
            }
            Operation::Guard => {
                let &(entry, _) = frame.branches.last()?;
                if entry != frame.memory {
                    return None;
                }
            }
            Operation::Apply(op, args) => {
                let [a, b] = args.map(|v| frame.get(v));
                return Some(self.scalars.apply(op, a, b));
            }
            Operation::Write(base, ref role, index, value) => {
                let Subscript::Value(base) = frame.get(base)? else {
                    return None;
                };
                let index = match index {
                    Some(i) => Some(frame.get(i)?),
                    None => None,
                };
                let write = Transition::Write(base, role, frame.get(value)?, true, index);
                let op = transfers.operation(write);
                frame.memory = transfers.state(frame.memory, op, None).0;
            }
            Operation::Fork => frame.branches.push((frame.memory, None)),
            Operation::Arm => {
                let (start, left) = frame.branches.last_mut()?;
                if left.is_some_and(|prior| prior != frame.memory) {
                    return None;
                }
                *left = Some(frame.memory);
                frame.memory = *start;
            }
            Operation::Join => {
                let (entry, left) = frame.branches.pop()?;
                if frame.memory != left.unwrap_or(entry) {
                    return None;
                }
            }
            Operation::Call(..) => unreachable!(),
        }
        Some(None)
    }

    // Invoke a closed expression over the current capture versions. Loads
    // belong to this invocation. An operator memo from another invocation
    // cannot stand in for a read of a captured cell.
    pub(super) fn reader(
        &mut self,
        reader: &'a Reader,
        keys: &'a Subscripts,
        numbers: &mut [Id],
        memory: Id,
    ) -> (Subscript, Subscript) {
        let saved = std::mem::take(&mut self.scalars.resolved);
        let mut operations = Subscript::Constructor;
        for &(id, base, ref role) in &reader.loads {
            let source = self.scalars.observation(base).unwrap_or(numbers[base]);
            let index = keys
                .indices
                .get(&id)
                .map(|&k| self.scalars.number(k, keys, numbers));
            numbers[id] = self.load(source, role, index, memory);
            operations = self
                .scalars
                .apply(
                    Operator::ArrayItem,
                    Some(operations),
                    Some(Subscript::Value(numbers[id])),
                )
                .expect("resolved reader load");
        }
        let result = self.scalars.number(reader.result, keys, numbers);
        self.scalars.resolved = saved;
        (operations, result)
    }

    // A load can have an equal value without dominating this use. Only
    // return a replacement when the earlier load is on the common prefix.
    pub(super) fn number(
        &mut self,
        nodes: &'a [Node],
        id: Id,
        indices: Option<&'a Subscripts>,
        numbers: &mut [Id],
        (version, prefix): (usize, bool),
    ) -> Option<Id> {
        // Agreement licenses scalar observations only. Keep the join of
        // allocation IDs intact for stores and executable calls.
        if let Node::Join(arms) = &nodes[id]
            && let Some((&first, rest)) = arms.split_first()
            && let Some(contents) = self.scalars.observation(first)
            && rest
                .iter()
                .all(|&v| self.scalars.observation(v) == Some(contents))
        {
            self.scalars
                .observations
                .insert(id, (contents, Some(self.scalars.mutation)));
            return None;
        }
        if let Some(keys) = indices
            && let Some(&(kind, ref items)) = keys.initializers.get(&id)
        {
            let mut contents = Subscript::EmptyArray;
            for &item in items {
                let value = self
                    .scalars
                    .receiver(item, Some(keys))
                    .unwrap_or_else(|| self.scalars.number(item, keys, numbers));
                contents = self
                    .scalars
                    .apply(Operator::ArrayItem, Some(contents), Some(value))
                    .expect("initializer operands");
            }
            let next = self.next_number();
            let first = *self.initializers.entry((kind, contents)).or_insert(next);
            self.scalars
                .observations
                .insert(id, (first, Some(self.scalars.mutation)));
            return None;
        }
        let (base, role) = match &nodes[id] {
            Node::Select(base, role) => (base, role),
            node if let Some(m) = indices => match m.loads.get(&id) {
                Some(ScalarLoad::Projection(base, role)) if matches!(node, Node::Plain) => {
                    (base, role)
                }
                Some(ScalarLoad::Read {
                    operation: Some(method),
                    scalar,
                    operands,
                    ..
                }) => {
                    // Capture the version at the read, even if a local
                    // saves this scalar for use after a later mutation.
                    let inputs = self
                        .scalars
                        .receiver(*operands, Some(m))
                        .unwrap_or_else(|| self.scalars.number(*operands, m, numbers));
                    let first = self.read(*method, inputs, version, Some(id));
                    if *scalar && matches!(node, Node::Plain | Node::Join(_)) {
                        numbers[id] = first;
                    }
                    let saved = (!scalar).then_some(self.scalars.mutation);
                    self.scalars.observations.insert(id, (first, saved));
                    return None;
                }
                _ => return None,
            },
            _ => return None,
        };
        let subscript = match role {
            Role::Field(_) | Role::Payload(..) => None,
            Role::Element if self.weak => None,
            Role::Element
                if let Some(m) = indices
                    && let Some(index) = m.indices.get(&id) =>
            {
                Some(self.scalars.number(*index, m, numbers))
            }
            _ => return None,
        };
        let mut source = numbers[*base];
        if !self.weak
            && let Some(contents) = self.scalars.observation(*base)
        {
            if matches!(nodes[id], Node::Plain) {
                source = contents;
            } else {
                // An intermediate selection can feed another observation,
                // but a write through it still belongs to this allocation.
                let child = self.load(contents, role, subscript, version);
                self.scalars
                    .observations
                    .insert(id, (child, Some(self.scalars.mutation)));
            }
        }
        let key = (source, role, subscript, version);
        let (first, dominates) = *self.loads.entry(key).or_insert((id, prefix));
        numbers[id] = first;
        dominates.then_some(first)
    }
}

impl<'a> ReadNumbers<'a> {
    // A committed update belongs to this arm. Only immutable snapshots
    // or contents untouched since the fork can flow to another arm.
    pub(super) fn invalidate_branch(&mut self, entry: Id) {
        if self.scalars.mutation != entry {
            self.scalars.mutation += 1;
        }
    }
    pub(super) fn observe_inputs(&mut self, indices: Option<&Subscripts>) {
        if let Some(keys) = indices {
            for load in keys.loads.values() {
                if let ScalarLoad::Projection(base, _) = load {
                    self.observed.insert(*base);
                }
            }
            for reader in keys.readers.values() {
                self.observed.extend(reader.loads.iter().map(|v| v.1));
            }
        }
    }
    pub(super) fn data_step(
        &mut self,
        step: &'a Step,
        nodes: &'a [Node],
        indices: Option<&'a Subscripts>,
        numbers: &mut [Id],
        state: &FoldState,
        (i, memory): (Id, Id),
    ) -> Option<Transition<'a>> {
        Some(match *step {
            Step::Eval(id) => match &nodes[id] {
                Node::Select(..)
                    if let Some(&ordinal) = self.ordinals.get(&id)
                        && let Some(contents) = self.scalars.observation(id) =>
                {
                    Transition::PrivateLoad(ordinal, contents)
                }
                Node::Select(..) => Transition::Load(numbers[id]),
                Node::Call(target, args) => {
                    Transition::Call(*target, state.arguments(id, args, numbers))
                }
                _ => return None,
            },
            Step::Write(base, ref role, v, at) => {
                let write = self.scalars.write((base, role, v, at), indices, numbers);
                let prior = self.scalars.observation(base);
                self.scalars.mutation += 1;
                if self.observed.contains(&base)
                    && let Some(&ordinal) = self.ordinals.get(&base)
                    && let Some(old) = prior
                    && let Transition::Write(_, _, rhs, _, index) = write
                    && (index.is_some() || matches!(role, Role::Field(_)))
                    && !matches!(rhs, Subscript::Value(UNKNOWN | PLAIN))
                {
                    let next = self.next_number();
                    let updated = *self.updates.entry((old, role, index, rhs)).or_insert(next);
                    self.scalars
                        .observations
                        .insert(base, (updated, Some(self.scalars.mutation)));
                    Transition::Private(ordinal, updated)
                } else {
                    write
                }
            }
            Step::Writable(id) => Transition::Writable(numbers[id]),
            Step::Invoke(target, ref args, out, _) => {
                if !self.weak
                    && args.is_empty()
                    && let Some(keys) = indices
                    && let Some(reader) = keys.readers.get(&target)
                {
                    let (operations, value) = self.reader(reader, keys, numbers, memory);
                    self.scalars.forwarded.insert(out, value);
                    Transition::Observe(operations, value)
                } else {
                    self.scalars.mutation += 1;
                    Transition::Site(i)
                }
            }
            Step::CallEdge(_) => Transition::Site(i),
            Step::Control(_) | Step::Exit(_) => unreachable!(),
        })
    }
}
