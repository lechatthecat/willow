//! Observed generic-state maps. Journals own keys and fingerprints, never maps.
use crate::diagnostics::Span;
use crate::semantic::array_method_effects::{Effect, returns::method_fingerprint};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use serde_json::Value;
use std::{
    borrow::Borrow,
    cell::RefCell,
    collections::{HashMap, HashSet, hash_map},
    hash::{Hash, Hasher},
    ops::{Deref, DerefMut, Index},
};

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Key {
    pub field: String,
    pub key: Option<Value>,
    #[serde(skip)]
    encoded: Option<String>,
}
impl Key {
    pub fn new(field: impl Into<String>, key: Option<Value>) -> Self {
        let encoded = key
            .as_ref()
            .map(|key| serde_json::to_string(key).expect("journal key"));
        Self {
            field: field.into(),
            key,
            encoded,
        }
    }
}
impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.field == other.field && self.encoded == other.encoded
    }
}
impl Eq for Key {}
impl Hash for Key {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.field.hash(state);
        self.encoded.hash(state);
    }
}
impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            field: String,
            key: Option<Value>,
        }
        let wire = Wire::deserialize(deserializer)?;
        Ok(Self::new(wire.field, wire.key))
    }
}

#[derive(Debug, Default)]
pub(crate) struct Journal {
    methods: std::collections::BTreeMap<Span, Option<Effect>>,
    pub reads: HashMap<Key, Value>,
    pub touched: HashSet<Key>,
    // Only overwritten entries are retained. A whole-map read can then recover
    // its entry state without an O(map size) snapshot around every mutation.
    before: HashMap<Key, Value>,
}
/// Observation state is owned by a checker or its shared template registry.
#[derive(Clone, Debug, Default)]
pub(crate) struct JournalContext(std::rc::Rc<RefCell<JournalState>>);
#[derive(Debug, Default)]
struct JournalState {
    next: u64,
    stack: Vec<(u64, Journal)>,
}
impl JournalContext {
    pub(crate) fn active_capture_id(&self) -> Option<u64> {
        self.0.as_ref().borrow().stack.last().map(|(id, _)| *id)
    }
    pub(crate) fn is_active(&self) -> bool {
        !self.0.as_ref().borrow().stack.is_empty()
    }
    pub(crate) fn begin(&self) -> Capture {
        let mut state = self.0.borrow_mut();
        let id = state.next;
        state.next = id.checked_add(1).expect("journal identities exhausted");
        state.stack.push((id, Journal::default()));
        Capture {
            context: self.clone(),
            id,
            finished: false,
        }
    }
    pub(crate) fn begin_with(&self, other: &Self) -> Captures {
        Captures {
            first: self.begin(),
            second: (!std::rc::Rc::ptr_eq(&self.0, &other.0)).then(|| other.begin()),
        }
    }
}
pub(crate) struct Captures {
    first: Capture,
    second: Option<Capture>,
}
impl Captures {
    pub(crate) fn finish(self) -> Journal {
        let mut result = self.first.finish();
        if let Some(second) = self.second {
            let second = second.finish();
            // Checker and registry fields use disjoint labels.
            result.reads.extend(second.reads);
            result.touched.extend(second.touched);
            result.before.extend(second.before);
        }
        result
    }
}
pub(crate) struct Capture {
    context: JournalContext,
    id: u64,
    finished: bool,
}
impl Capture {
    fn remove(&self) -> Journal {
        let mut state = self.context.0.borrow_mut();
        // Normal nested completion is constant time. Support abandoning an
        // outer capture without disturbing surviving inner observations.
        if state.stack.last().is_some_and(|(id, _)| *id == self.id) {
            return state
                .stack
                .pop()
                .expect("journal completion matches an active capture")
                .1;
        }
        let index = state
            .stack
            .iter()
            .position(|(id, _)| *id == self.id)
            .expect("live journal");
        state.stack.remove(index).1
    }
    pub fn finish(mut self) -> Journal {
        let mut journal = self.remove();
        self.finished = true;
        let methods = std::mem::take(&mut journal.methods);
        if !methods.is_empty() {
            let spans = methods.keys().copied().collect::<Vec<_>>();
            let key = Key::new(
                "array_methods",
                Some(crate::compiler_db::syntax::artifact(&spans).expect("method keys")),
            );
            journal
                .reads
                .insert(key, method_fingerprint(methods.into_values()));
        }
        journal
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        if !self.finished {
            self.remove();
        }
    }
}
fn canonical(value: impl Serialize) -> Value {
    crate::compiler_db::syntax::semantic(&value)
}
fn entry(value: Option<&()>) -> Value {
    serde_json::json!([value.is_some(), null])
}
fn own_write(journal: &Journal, key: &Key) -> bool {
    journal.touched.contains(key) || journal.touched.contains(&Key::new(&key.field, None))
}
impl JournalContext {
    // Snapshot immutable declaration facts once. The plans still share
    // their arenas until all roots of this capture have been observed.
    pub(crate) fn read_method(&self, span: Span, effect: Option<&Effect>) {
        for (_, journal) in &mut self.0.borrow_mut().stack {
            journal
                .methods
                .entry(span)
                .or_insert_with(|| effect.cloned());
        }
    }

    pub(crate) fn read(&self, key: Key, value: Value) {
        {
            for (_, journal) in self.0.borrow_mut().stack.iter_mut() {
                if !own_write(journal, &key) {
                    journal
                        .reads
                        .entry(key.clone())
                        .or_insert_with(|| value.clone());
                }
            }
        }
    }
}

fn baseline(journal: &Journal, field: &str, current: &Value) -> Value {
    let whole = Key::new(field, None);
    if let Some(before) = journal.before.get(&whole) {
        return before.clone();
    }
    let mut entries: HashMap<String, (Value, Value)> = current
        .as_array()
        .expect("map entries")
        .iter()
        .map(|pair| {
            let pair = pair.as_array().expect("map pair");
            (
                serde_json::to_string(&pair[0]).expect("map key"),
                (pair[0].clone(), pair[1].clone()),
            )
        })
        .collect();
    for (key, value) in &journal.before {
        if key.field != field {
            continue;
        }
        let Some(encoded) = &key.encoded else {
            continue;
        };
        let parts = value.as_array().expect("entry fingerprint");
        if parts[0] == Value::Bool(true) {
            entries.insert(
                encoded.clone(),
                (
                    key.key
                        .clone()
                        .expect("an encoded map entry always retains its original key"),
                    parts[1].clone(),
                ),
            );
        } else {
            entries.remove(encoded);
        }
    }
    let mut entries: Vec<_> = entries.into_iter().collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Value::Array(
        entries
            .into_iter()
            .map(|(_, (key, value))| Value::Array(vec![key, value]))
            .collect(),
    )
}
impl JournalContext {
    fn read_whole(&self, field: &str, value: Value) {
        {
            for (_, journal) in self.0.borrow_mut().stack.iter_mut() {
                let key = Key::new(field, None);
                if !own_write(journal, &key) && !journal.reads.contains_key(&key) {
                    let before = baseline(journal, field, &value);
                    journal.reads.insert(key, before);
                }
            }
        }
    }
}

impl JournalContext {
    pub(crate) fn write(&self, key: Key, before: Value) {
        {
            for (_, journal) in self.0.borrow_mut().stack.iter_mut() {
                if !own_write(journal, &key) {
                    let before = if key.key.is_none() {
                        baseline(journal, &key.field, &before)
                    } else {
                        before.clone()
                    };
                    journal.before.entry(key.clone()).or_insert(before);
                }
                journal.touched.insert(key.clone());
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Map<K: Eq + Hash + Serialize, V: Serialize> {
    context: JournalContext,
    label: &'static str,
    inner: HashMap<K, V>,
    // Cloning a map clones this memo independently: divergent clones must not
    // publish fingerprints of different values into one shared cache.
    fingerprints: RefCell<HashMap<String, Value>>,
}
impl<K: Eq + Hash + Serialize, V: Serialize> Default for Map<K, V> {
    fn default() -> Self {
        Self::new("", &JournalContext::default())
    }
}
impl<K: Eq + Hash + Serialize, V: Serialize> Map<K, V> {
    pub fn new(label: &'static str, context: &JournalContext) -> Self {
        Self {
            context: context.clone(),
            label,
            inner: HashMap::new(),
            fingerprints: RefCell::new(HashMap::new()),
        }
    }
    pub fn raw(&self) -> &HashMap<K, V> {
        &self.inner
    }
    fn key<Q: Serialize + ?Sized>(&self, key: &Q) -> Key {
        Key::new(
            self.label,
            Some(crate::compiler_db::syntax::artifact(key).expect("map key")),
        )
    }
    /// One serialization per key/value epoch, shared by every reader of this
    /// map. Persisted dependencies retain only the fixed-size digest, while
    /// output_value continues to carry the complete replay payload.
    fn fingerprint(&self, key: &Key, value: Option<&V>) -> Value {
        let encoded = key.encoded.as_ref().expect("entry key");
        let cached = self.fingerprints.borrow().get(encoded).cloned();
        if let Some(cached) = cached {
            return cached;
        }
        let fingerprint = if let Some(value) = value {
            use sha2::{Digest, Sha256};
            let normalized = canonical(value);
            let digest = Sha256::digest(serde_json::to_vec(&normalized).expect("map fingerprint"));
            serde_json::json!([true, format!("{:x}", crate::hex::Hex(&digest))])
        } else {
            serde_json::json!([false, null])
        };
        self.fingerprints
            .borrow_mut()
            .insert(encoded.clone(), fingerprint.clone());
        fingerprint
    }
    fn whole(&self) -> Value {
        let mut pairs: Vec<_> = self
            .inner
            .iter()
            .map(|(key, value)| {
                let key = self.key(key);
                let fingerprint = self.fingerprint(&key, Some(value));
                (
                    key.encoded
                        .expect("map entry keys always have cached encodings"),
                    Value::Array(vec![
                        key.key.expect("map journal keys carry their entry key"),
                        fingerprint[1].clone(),
                    ]),
                )
            })
            .collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        Value::Array(pairs.into_iter().map(|(_, pair)| pair).collect())
    }
    fn observe_whole(&self) {
        if self.context.is_active() {
            self.context.read_whole(self.label, self.whole());
        }
    }
    pub fn get<Q: Hash + Eq + Serialize + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let value = self.inner.get(key);
        if self.context.is_active() {
            let key = self.key(key);
            let fingerprint = self.fingerprint(&key, value);
            self.context.read(key, fingerprint);
        }
        value
    }
    pub fn contains_key<Q: Hash + Eq + Serialize + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.get(key).is_some()
    }
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        let active = self.context.is_active();
        if active || !self.fingerprints.get_mut().is_empty() {
            let observed = self.key(&key);
            if active {
                self.context.write(
                    observed.clone(),
                    self.fingerprint(&observed, self.inner.get(&key)),
                );
            }
            self.fingerprints.get_mut().remove(
                observed
                    .encoded
                    .as_ref()
                    .expect("map entry keys always have cached encodings"),
            );
        }
        self.inner.insert(key, value)
    }
    #[cfg(test)]
    pub fn remove<Q: Hash + Eq + Serialize + ?Sized>(&mut self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        let active = self.context.is_active();
        if active || !self.fingerprints.get_mut().is_empty() {
            let observed = self.key(key);
            if active {
                self.context.write(
                    observed.clone(),
                    self.fingerprint(&observed, self.inner.get(key)),
                );
            }
            self.fingerprints
                .get_mut()
                .remove(observed.encoded.as_ref().unwrap());
        }
        self.inner.remove(key)
    }
    pub fn entry(&mut self, key: K) -> hash_map::Entry<'_, K, V> {
        let active = self.context.is_active();
        if active || !self.fingerprints.get_mut().is_empty() {
            let observed = self.key(&key);
            if active {
                let fingerprint = self.fingerprint(&observed, self.inner.get(&key));
                self.context.read(observed.clone(), fingerprint.clone());
                self.context.write(observed.clone(), fingerprint);
            }
            // Entry exposes &mut V, including occupied entries returned by
            // or_insert. Invalidate before lending that mutable reference.
            self.fingerprints.get_mut().remove(
                observed
                    .encoded
                    .as_ref()
                    .expect("map entry keys always have cached encodings"),
            );
        }
        self.inner.entry(key)
    }
    pub fn extend<I: IntoIterator<Item = (K, V)>>(&mut self, iter: I) {
        for (key, value) in iter {
            self.insert(key, value);
        }
    }
    pub fn iter(&self) -> hash_map::Iter<'_, K, V> {
        self.observe_whole();
        self.inner.iter()
    }
    #[cfg(test)]
    pub fn values(&self) -> hash_map::Values<'_, K, V> {
        self.observe_whole();
        self.inner.values()
    }
    pub fn len(&self) -> usize {
        self.observe_whole();
        self.inner.len()
    }
    pub fn is_empty(&self) -> bool {
        self.observe_whole();
        self.inner.is_empty()
    }
}
impl<K: Eq + Hash + Serialize + DeserializeOwned, V: Serialize> Map<K, V> {
    /// Validate a decoded dependency key before any replay mutates state.
    pub fn validate_key(&self, key: &Key) -> anyhow::Result<()> {
        anyhow::ensure!(key.field == self.label, "journal field mismatch");
        if let Some(value) = &key.key {
            let decoded: K = crate::compiler_db::syntax::decode_artifact(value.clone())?;
            anyhow::ensure!(
                crate::compiler_db::syntax::artifact(decoded)? == *value,
                "noncanonical journal key"
            );
        }
        Ok(())
    }
    /// Fingerprint lookup bypassing observation; keys identify the owning field.
    pub fn read_value(&self, key: &Key) -> Value {
        match &key.key {
            None => self.whole(),
            Some(value) => crate::compiler_db::syntax::decode_artifact::<K>(value.clone())
                .map_or(Value::Null, |decoded| {
                    self.fingerprint(key, self.inner.get(&decoded))
                }),
        }
    }
    pub fn output_value(&self, key: &Key) -> Value {
        match &key.key {
            None => crate::compiler_db::syntax::artifact(self.inner.iter().collect::<Vec<_>>())
                .expect("journal output"),
            Some(key) => crate::compiler_db::syntax::decode_artifact::<K>(key.clone()).map_or(
                Value::Null,
                |key| {
                    let value = self.inner.get(&key);
                    crate::compiler_db::syntax::artifact((value.is_some(), value))
                        .expect("journal output")
                },
            ),
        }
    }
}
impl<K: Eq + Hash + Serialize + DeserializeOwned, V: Serialize + DeserializeOwned> Map<K, V> {
    /// Replay uses raw values, not canonical dependency fingerprints.
    pub fn restore_value(&mut self, key: &Key, value: Value) -> anyhow::Result<()> {
        self.validate_key(key)?;
        if let Some(encoded) = &key.key {
            let decoded = crate::compiler_db::syntax::decode_artifact::<K>(encoded.clone())?;
            let (present, value): (bool, Value) =
                crate::compiler_db::syntax::decode_artifact(value)?;
            if present {
                let value = crate::compiler_db::syntax::decode_artifact(value)?;
                self.fingerprints.get_mut().remove(
                    key.encoded
                        .as_ref()
                        .expect("map entry keys always have cached encodings"),
                );
                self.inner.insert(decoded, value);
            } else {
                self.fingerprints.get_mut().remove(
                    key.encoded
                        .as_ref()
                        .expect("map entry keys always have cached encodings"),
                );
                self.inner.remove(&decoded);
            }
        } else {
            let entries = crate::compiler_db::syntax::decode_artifact::<Vec<(K, V)>>(value)?;
            self.fingerprints.get_mut().clear();
            self.inner = entries.into_iter().collect();
        }
        Ok(())
    }
}
impl<K, V, Q> Index<&Q> for Map<K, V>
where
    K: Eq + Hash + Serialize + Borrow<Q>,
    V: Serialize,
    Q: Eq + Hash + Serialize + ?Sized,
{
    type Output = V;
    fn index(&self, key: &Q) -> &Self::Output {
        self.get(key).expect("no entry found for key")
    }
}
impl<K: Eq + Hash + Serialize, V: Serialize> Deref for Map<K, V> {
    type Target = HashMap<K, V>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl<K: Eq + Hash + Serialize, V: Serialize> DerefMut for Map<K, V> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.observe_whole();
        if self.context.is_active() {
            self.context.write(Key::new(self.label, None), self.whole());
        }
        self.fingerprints.get_mut().clear();
        &mut self.inner
    }
}
impl<K: Eq + Hash + Serialize, V: Serialize> Serialize for Map<K, V> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.inner.iter().collect::<Vec<_>>().serialize(serializer)
    }
}
impl<'de, K: Eq + Hash + Serialize + Deserialize<'de>, V: Serialize + Deserialize<'de>>
    Deserialize<'de> for Map<K, V>
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self {
            context: Default::default(),
            label: "",
            fingerprints: RefCell::new(HashMap::new()),
            inner: Vec::<(K, V)>::deserialize(deserializer)?
                .into_iter()
                .collect(),
        })
    }
}

/// Set variant uses the map journal's presence encoding, so a repeated
/// insertion still records the state that a cached operation must restore.
#[derive(Clone, Debug)]
pub(crate) struct Set<K: Eq + Hash + Serialize> {
    context: JournalContext,
    label: &'static str,
    inner: HashSet<K>,
}
impl<K: Eq + Hash + Serialize> Default for Set<K> {
    fn default() -> Self {
        Self::new("", &JournalContext::default())
    }
}
impl<K: Eq + Hash + Serialize> Set<K> {
    pub fn new(label: &'static str, context: &JournalContext) -> Self {
        Self {
            context: context.clone(),
            label,
            inner: HashSet::new(),
        }
    }
    #[cfg(test)]
    pub fn raw(&self) -> &HashSet<K> {
        &self.inner
    }
    pub fn into_raw(self) -> HashSet<K> {
        self.inner
    }
    fn key<Q: Serialize + ?Sized>(&self, key: &Q) -> Key {
        Key::new(
            self.label,
            Some(crate::compiler_db::syntax::artifact(key).expect("set key")),
        )
    }
    fn whole(&self) -> Value {
        let mut entries: Vec<_> = self
            .inner
            .iter()
            .map(|key| {
                let key = crate::compiler_db::syntax::artifact(key).expect("set key");
                (
                    serde_json::to_string(&key).expect("set key"),
                    Value::Array(vec![key, Value::Null]),
                )
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        Value::Array(entries.into_iter().map(|(_, value)| value).collect())
    }
    fn observe_whole(&self) {
        if self.context.is_active() {
            self.context.read_whole(self.label, self.whole());
        }
    }
    pub fn contains<Q: Hash + Eq + Serialize + ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        let present = self.inner.contains(key);
        if self.context.is_active() {
            self.context
                .read(self.key(key), entry(present.then_some(&())));
        }
        present
    }
    pub fn insert(&mut self, key: K) -> bool {
        if self.context.is_active() {
            let journal_key = self.key(&key);
            let before = entry(self.inner.contains(&key).then_some(&()));
            self.context.read(journal_key.clone(), before.clone());
            self.context.write(journal_key, before);
        }
        self.inner.insert(key)
    }
    #[cfg(test)]
    pub fn remove<Q: Hash + Eq + Serialize + ?Sized>(&mut self, key: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        if self.context.is_active() {
            let journal_key = self.key(key);
            let before = entry(self.inner.contains(key).then_some(&()));
            self.context.read(journal_key.clone(), before.clone());
            self.context.write(journal_key, before);
        }
        self.inner.remove(key)
    }
    pub fn extend<I: IntoIterator<Item = K>>(&mut self, values: I) {
        for key in values {
            if self.context.is_active() {
                self.context.write(
                    self.key(&key),
                    entry(self.inner.contains(&key).then_some(&())),
                );
            }
            self.inner.insert(key);
        }
    }
    pub fn iter(&self) -> std::collections::hash_set::Iter<'_, K> {
        self.observe_whole();
        self.inner.iter()
    }
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.observe_whole();
        self.inner.len()
    }
}
impl<K: Eq + Hash + Serialize + DeserializeOwned> Set<K> {
    /// Validate a decoded dependency key before any replay mutates state.
    pub fn validate_key(&self, key: &Key) -> anyhow::Result<()> {
        anyhow::ensure!(key.field == self.label, "journal field mismatch");
        if let Some(value) = &key.key {
            let decoded: K = crate::compiler_db::syntax::decode_artifact(value.clone())?;
            anyhow::ensure!(
                crate::compiler_db::syntax::artifact(decoded)? == *value,
                "noncanonical journal key"
            );
        }
        Ok(())
    }
    pub fn read_value(&self, key: &Key) -> Value {
        match &key.key {
            None => self.whole(),
            Some(key) => crate::compiler_db::syntax::decode_artifact::<K>(key.clone())
                .map_or(Value::Null, |key| {
                    entry(self.inner.contains(&key).then_some(&()))
                }),
        }
    }
    pub fn output_value(&self, key: &Key) -> Value {
        self.read_value(key)
    }
    pub fn restore_value(&mut self, key: &Key, value: Value) -> anyhow::Result<()> {
        self.validate_key(key)?;
        if let Some(key) = &key.key {
            let key = crate::compiler_db::syntax::decode_artifact::<K>(key.clone())?;
            let (present, _): (bool, ()) = serde_json::from_value(value)?;
            if present {
                self.inner.insert(key);
            } else {
                self.inner.remove(&key);
            }
        } else {
            self.inner = crate::compiler_db::syntax::decode_artifact::<Vec<(K, ())>>(value)?
                .into_iter()
                .map(|(key, ())| key)
                .collect();
        }
        Ok(())
    }
}
impl<K: Eq + Hash + Serialize> Deref for Set<K> {
    type Target = HashSet<K>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl<K: Eq + Hash + Serialize> DerefMut for Set<K> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.observe_whole();
        if self.context.is_active() {
            self.context.write(Key::new(self.label, None), self.whole());
        }
        &mut self.inner
    }
}
impl<K: Eq + Hash + Serialize> FromIterator<K> for Set<K> {
    fn from_iter<I: IntoIterator<Item = K>>(iter: I) -> Self {
        Self {
            context: Default::default(),
            label: "",
            inner: iter.into_iter().collect(),
        }
    }
}
impl<K: Eq + Hash + Serialize> Extend<K> for Set<K> {
    fn extend<I: IntoIterator<Item = K>>(&mut self, iter: I) {
        Set::extend(self, iter);
    }
}
impl<K: Eq + Hash + Serialize> IntoIterator for Set<K> {
    type Item = K;
    type IntoIter = std::collections::hash_set::IntoIter<K>;
    fn into_iter(self) -> Self::IntoIter {
        self.observe_whole();
        self.inner.into_iter()
    }
}
impl<'a, K: Eq + Hash + Serialize> IntoIterator for &'a Set<K> {
    type Item = &'a K;
    type IntoIter = std::collections::hash_set::Iter<'a, K>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
impl<K: Eq + Hash + Serialize> Serialize for Set<K> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.inner.serialize(serializer)
    }
}
impl<'de, K: Eq + Hash + Serialize + Deserialize<'de>> Deserialize<'de> for Set<K> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self {
            context: Default::default(),
            label: "",
            inner: HashSet::<K>::deserialize(deserializer)?,
        })
    }
}

impl JournalContext {
    pub(crate) fn has_written(&self, key: &Key) -> bool {
        {
            self.0
                .as_ref()
                .borrow()
                .stack
                .last()
                .is_some_and(|(_, journal)| own_write(journal, key))
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn journal_contexts_isolate_interleaved_maps_at_increasing_sizes() {
        for count in [16, 64, 256] {
            let first = JournalContext::default();
            let second = JournalContext::default();
            let mut a = Map::new("values", &first);
            let mut b = Map::new("values", &second);
            let ca = first.begin();
            let cb = second.begin();
            for key in 0..count {
                assert!(a.get(&key).is_none());
                a.insert(key, key);
                b.insert(key + count, key);
            }
            let a = ca.finish();
            let b = cb.finish();
            assert_eq!((a.reads.len(), a.touched.len()), (count, count));
            assert_eq!((b.reads.len(), b.touched.len()), (0, count));
            assert!(a.touched.is_disjoint(&b.touched));
            assert!(!first.is_active());
            assert!(!second.is_active());
        }
    }

    #[test]
    fn journal_context_pair_merges_checker_and_shared_registry_observations() {
        let checker = JournalContext::default();
        let registry = JournalContext::default();
        let mut local = Map::new("local", &checker);
        let mut shared = Map::new("registry", &registry);
        let captures = checker.begin_with(&registry);
        local.insert(1, 10);
        shared.insert(2, 20);
        assert_eq!(captures.finish().touched.len(), 2);
        let captures = checker.begin_with(&checker);
        assert_eq!(checker.0.as_ref().borrow().stack.len(), 1);
        assert_eq!(captures.finish().touched.len(), 0);
    }

    #[test]
    fn journal_context_unwind_and_out_of_order_drop_preserve_surviving_capture() {
        let context = JournalContext::default();
        let mut map = Map::new("values", &context);
        let outer = context.begin();
        let inner = context.begin();
        drop(outer);
        map.insert(1, 2);
        assert_eq!(inner.finish().touched.len(), 1);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _capture = context.begin();
                map.insert(2, 3);
                panic!("cancel capture");
            }))
            .is_err()
        );
        assert!(!context.is_active());
        let capture = context.begin();
        assert_eq!(map.get(&2), Some(&3));
        assert_eq!(capture.finish().reads.len(), 1);
    }

    #[test]
    fn typed_span_keys_and_values_relocate_in_sparse_and_whole_journals() {
        let context = JournalContext::default();
        use crate::compiler_db::syntax::Correspondence;
        use crate::diagnostics::Span;
        let old = Span::new(1, 2, 1, 1);
        let new = Span::new(10, 20, 2, 3);
        let mut correspondence = Correspondence::default();
        correspondence.spans.insert(old, new);
        let mut map = Map::new("spans", &context);
        map.insert(old, Some(old));
        let mut set = Set::new("spans", &context);
        set.insert(old);
        for key in [map.key(&old), Key::new("spans", None)] {
            let moved = correspondence.remap(&key).unwrap();
            let payload = correspondence.remap(&map.output_value(&key)).unwrap();
            let mut restored: Map<Span, Option<Span>> = Map::new("spans", &context);
            restored.restore_value(&moved, payload).unwrap();
            assert_eq!(restored.raw().get(&new), Some(&Some(new)));
            assert!(!restored.raw().contains_key(&old));
            let payload = correspondence.remap(&set.output_value(&key)).unwrap();
            let mut restored: Set<Span> = Set::new("spans", &context);
            restored.restore_value(&moved, payload).unwrap();
            assert!(restored.raw().contains(&new));
            assert!(!restored.raw().contains(&old));
        }
    }

    use super::*;
    #[test]
    fn precheck_journal_records_negative_reads_and_own_writes() {
        let context = JournalContext::default();
        let mut map = Map::<String, i32>::new("values", &context);
        let capture = context.begin();
        assert_eq!(map.get("missing"), None);
        map.insert("new".into(), 3);
        assert_eq!(map.get("new"), Some(&3));
        let journal = capture.finish();
        assert_eq!(journal.reads.len(), 1);
        assert_eq!(journal.touched.len(), 1);
    }
    #[test]
    fn precheck_journal_nested_capture_and_whole_read_preserve_entry_state() {
        let context = JournalContext::default();
        let mut map = Map::<String, i32>::new("values", &context);
        map.insert("old".into(), 1);
        let whole = Key::new("values", None);
        let outer_before = map.read_value(&whole);
        let outer = context.begin();
        map.insert("old".into(), 2);
        let inner_before = map.read_value(&whole);
        let inner = context.begin();
        map.insert("new".into(), 3);
        let _ = map.values().count();
        let inner = inner.finish();
        let outer = outer.finish();
        let key = Key::new("values", None);
        assert_eq!(outer.reads[&key], outer_before);
        assert_eq!(inner.reads[&key], inner_before);
        assert_eq!(outer.touched.len(), 2);
        assert_eq!(inner.touched.len(), 1);
        assert!(!context.is_active());
    }
    #[test]
    fn precheck_journal_replays_raw_values_without_observation() {
        let context = JournalContext::default();
        let mut source = Map::<String, i32>::new("values", &context);
        let capture = context.begin();
        source.insert("a".into(), 7);
        let journal = capture.finish();
        let mut target = Map::<String, i32>::new("values", &context);
        let guard = context.begin();
        for key in journal.touched {
            target
                .restore_value(&key, source.output_value(&key))
                .unwrap();
        }
        assert!(guard.finish().touched.is_empty());
        assert_eq!(target.raw().get("a"), Some(&7));
        let abandoned = context.begin();
        drop(abandoned);
        assert!(!context.is_active());
    }
    #[test]
    fn precheck_journal_unit_values_are_distinct_from_absence() {
        let context = JournalContext::default();
        let mut map = Map::<String, ()>::new("requests", &context);
        let key = Key::new("requests", Some(Value::String("one".into())));
        assert_eq!(map.read_value(&key), serde_json::json!([false, null]));
        map.insert("one".into(), ());
        assert_eq!(map.output_value(&key), serde_json::json!([true, null]));
        let present = map.read_value(&key);
        assert_eq!(present[0], Value::Bool(true));
        assert!(present[1].is_string());
        let mut restored = Map::<String, ()>::new("requests", &context);
        restored
            .restore_value(&key, map.output_value(&key))
            .unwrap();
        assert!(restored.contains_key("one"));
        map.remove("one");
        restored
            .restore_value(&key, map.output_value(&key))
            .unwrap();
        assert!(!restored.contains_key("one"));
    }
    #[test]
    fn precheck_journal_set_presence_and_repeated_insertion_replay() {
        let context = JournalContext::default();
        let mut set = Set::<String>::new("names", &context);
        set.insert("existing".into());
        let capture = context.begin();
        assert!(!set.contains("missing"));
        assert!(!set.insert("existing".into()));
        assert!(set.contains("existing"));
        set.insert("new".into());
        assert!(set.contains("new"));
        let journal = capture.finish();
        assert_eq!(journal.reads.len(), 3);
        assert_eq!(journal.touched.len(), 2);
        let mut restored = Set::<String>::new("names", &context);
        for key in journal.touched {
            restored
                .restore_value(&key, set.output_value(&key))
                .unwrap();
        }
        assert_eq!(set.raw(), restored.raw());
        let capture = context.begin();
        set.remove("new");
        let journal = capture.finish();
        for key in journal.touched {
            restored
                .restore_value(&key, set.output_value(&key))
                .unwrap();
        }
        assert_eq!(set.raw(), restored.raw());
    }
    #[test]
    fn precheck_journal_index_reads_and_key_validation() {
        let context = JournalContext::default();
        let mut map = Map::<String, i32>::new("values", &context);
        map.insert("one".into(), 1);
        let capture = context.begin();
        assert_eq!(map["one"], 1);
        let journal = capture.finish();
        assert_eq!(journal.reads.len(), 1);
        let key = Key::new("values", Some(Value::String("one".into())));
        assert!(map.validate_key(&key).is_ok());
        assert!(
            map.validate_key(&Key::new("values", Some(Value::Bool(true))))
                .is_err()
        );
        assert!(
            map.validate_key(&Key::new("other", key.key.clone()))
                .is_err()
        );
        let set = Set::<String>::new("names", &context);
        assert!(set.validate_key(&Key::new("names", None)).is_ok());
        assert!(
            set.validate_key(&Key::new("names", Some(Value::Bool(true))))
                .is_err()
        );
    }
    #[derive(Clone, Deserialize)]
    struct CountedValue(Vec<u64>);
    thread_local! {
        static MAP_SERIALIZATION_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    }
    impl Serialize for CountedValue {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            MAP_SERIALIZATION_WORK.with(|work| {
                let (calls, elements) = work.get();
                work.set((calls + 1, elements + self.0.len()));
            });
            self.0.serialize(serializer)
        }
    }
    #[test]
    fn precheck_journal_map_fingerprints_serialize_once_per_value_epoch() {
        let context = JournalContext::default();
        for readers in [8, 32, 128] {
            for width in [8, 32, 128] {
                MAP_SERIALIZATION_WORK.with(|work| work.set((0, 0)));
                let assert_work = |calls| {
                    assert_eq!(
                        MAP_SERIALIZATION_WORK.with(|work| work.get()),
                        (calls, calls * width),
                        "readers={readers}, width={width}"
                    );
                };
                let mut map = Map::<String, CountedValue>::new("templates", &context);
                map.insert("shared".into(), CountedValue(vec![1; width]));
                assert_work(0); // No capture: insertion does not serialize a value.
                let key = Key::new("templates", Some(Value::String("shared".into())));
                let mut dependency_bytes = 0;
                for _ in 0..readers {
                    let capture = context.begin();
                    assert_eq!(map.get("shared").unwrap().0.len(), width);
                    let journal = capture.finish();
                    assert_eq!(journal.reads.len(), 1);
                    let recorded = &journal.reads[&key];
                    assert_eq!(*recorded, map.read_value(&key));
                    dependency_bytes += serde_json::to_vec(recorded).unwrap().len();
                }
                assert_work(1);
                assert!(dependency_bytes <= readers * 80);
                let whole_key = Key::new("templates", None);
                assert_eq!(map.read_value(&whole_key).as_array().unwrap().len(), 1);
                assert_work(1);

                map.insert("shared".into(), CountedValue(vec![2; width]));
                let inserted = map.read_value(&key);
                assert_work(2);
                map.entry("shared".into())
                    .and_modify(|value| value.0[0] = 3);
                assert_ne!(map.read_value(&key), inserted);
                assert_work(3);
                map.get_mut("shared").unwrap().0[0] = 4; // DerefMut invalidates.
                let original = map.read_value(&key);
                assert_work(4);
                let mut cloned = map.clone();
                assert_eq!(cloned.read_value(&key), original);
                cloned.insert("shared".into(), CountedValue(vec![5; width]));
                assert_ne!(cloned.read_value(&key), original);
                assert_eq!(map.read_value(&key), original);
                assert_work(5); // Divergent cloned maps have independent memos.

                map.restore_value(&key, serde_json::json!([true, vec![6; width]]))
                    .unwrap();
                map.read_value(&key);
                assert_work(6);
                map.restore_value(&whole_key, serde_json::json!([["shared", vec![7; width]]]))
                    .unwrap();
                map.read_value(&key);
                assert_work(7);
                map.remove("shared");
                assert_eq!(map.read_value(&key), serde_json::json!([false, null]));
                assert_work(7);
                map.insert("shared".into(), CountedValue(vec![8; width]));
                map.read_value(&key);
                assert_work(8); // Negative fingerprints invalidate on insertion.
                let raw = map.output_value(&key);
                assert_eq!(raw[1].as_array().unwrap().len(), width);
                assert_work(9); // Replay payloads intentionally remain complete.
            }
        }
    }
}
