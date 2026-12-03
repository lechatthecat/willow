//! Borrowed lexical-key views of the historical evidence JSON schema.
//! Exhaustive destructuring makes new fields require an explicit wire decision.
use super::*;
use serde::ser::SerializeMap;

pub(super) struct Canonical<'a, T>(pub &'a T);

impl Serialize for Canonical<'_, EffectFact> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let EffectFact {
            effect,
            witness,
            paths,
        } = self.0;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("effect", effect)?;
        if let Some(paths) = paths {
            map.serialize_entry("paths", &Canonical(paths))?;
        }
        map.serialize_entry("witness", &Canonical(witness))?;
        map.end()
    }
}

impl Serialize for Canonical<'_, Witness> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Witness {
            kind,
            owner,
            target,
            cause,
            certainty,
            reason,
            awaited_type,
            spawned,
            owner_key: _,
            target_key: _,
            awaited: _,
        } = self.0;
        let mut map = serializer.serialize_map(None)?;
        if let Some(value) = awaited_type {
            map.serialize_entry("awaited_type", value)?;
        }
        if let Some(value) = cause {
            map.serialize_entry("cause", &Canonical(value))?;
        }
        if let Some(value) = certainty {
            map.serialize_entry("certainty", value)?;
        }
        map.serialize_entry("kind", kind)?;
        if let Some(value) = owner {
            map.serialize_entry("owner", value)?;
        }
        if let Some(value) = reason {
            map.serialize_entry("reason", value)?;
        }
        if let Some(value) = spawned {
            map.serialize_entry("spawned", value)?;
        }
        if let Some(value) = target {
            map.serialize_entry("target", value)?;
        }
        map.end()
    }
}

impl Serialize for Canonical<'_, Cause> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Cause {
            source,
            operation,
            kind,
            is_conservative,
            lock,
        } = self.0;
        let mut map = serializer.serialize_map(None)?;
        if *is_conservative {
            map.serialize_entry("is_conservative", is_conservative)?;
        }
        if let Some(value) = kind {
            map.serialize_entry("kind", value)?;
        }
        let (location, span) = match source {
            CauseSource::Captured { span } => (None, Some(span)),
            CauseSource::Located { location } => (Some(location), None),
        };
        if let Some(location) = location {
            map.serialize_entry("location", &location.as_ref().map(Canonical))?;
        }
        if let Some(value) = lock {
            map.serialize_entry("lock", &Canonical(value.as_ref()))?;
        }
        map.serialize_entry("operation", operation)?;
        if let Some(span) = span {
            map.serialize_entry("span", &Canonical(span))?;
        }
        map.end()
    }
}

impl Serialize for Canonical<'_, LockRecord> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let LockRecord {
            mode,
            target,
            ty,
            type_display,
            expression,
        } = self.0;
        let mut map = serializer.serialize_map(None)?;
        if let Some(value) = expression {
            map.serialize_entry("expression", value)?;
        }
        map.serialize_entry("mode", mode)?;
        map.serialize_entry("target", &target.as_ref().map(Canonical))?;
        // Type's flat wire nodes are primitives or single-key enum objects;
        // their nested arrays preserve order and need no canonical key sorting.
        if let Some(value) = ty {
            map.serialize_entry("type", value)?;
        }
        if let Some(value) = type_display {
            map.serialize_entry("type_display", value)?;
        }
        map.end()
    }
}

impl Serialize for Canonical<'_, SourcePoint> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            SourcePoint::Captured(span) => Canonical(span).serialize(serializer),
            SourcePoint::Located(location) => Canonical(location).serialize(serializer),
        }
    }
}

impl Serialize for Canonical<'_, Location> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Location {
            path,
            start,
            end,
            display,
        } = self.0;
        let mut map = serializer.serialize_map(None)?;
        let display = display
            .as_deref()
            .map(|super::super::DisplayPosition { line, column }| (line, column));
        if let Some((_, column)) = display {
            map.serialize_entry("column", column)?;
        }
        map.serialize_entry("end", end)?;
        if let Some((line, _)) = display {
            map.serialize_entry("line", line)?;
        }
        map.serialize_entry("path", path)?;
        map.serialize_entry("start", start)?;
        map.end()
    }
}

impl Serialize for Canonical<'_, Span> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Span {
            file_id,
            start,
            end,
            line,
            col,
        } = self.0;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("col", col)?;
        map.serialize_entry("end", end)?;
        map.serialize_entry("file_id", file_id)?;
        map.serialize_entry("line", line)?;
        map.serialize_entry("start", start)?;
        map.end()
    }
}

impl Serialize for Canonical<'_, BuiltinPaths> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let BuiltinPaths {
            normal,
            panic,
            scope,
            operation,
            location,
        } = self.0;
        let mut map = serializer.serialize_map(None)?;
        if let Some(value) = location {
            map.serialize_entry("location", &value.as_ref().map(Canonical))?;
        }
        map.serialize_entry("normal", &Canonical(normal))?;
        if let Some(value) = operation {
            map.serialize_entry("operation", value)?;
        }
        map.serialize_entry("panic", &Canonical(panic))?;
        map.serialize_entry("scope", scope)?;
        map.end()
    }
}

impl Serialize for Canonical<'_, AllocationPaths> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let AllocationPaths { may_allocate } = self.0;
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry("may_allocate", may_allocate)?;
        map.end()
    }
}
