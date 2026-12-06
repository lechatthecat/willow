//! Exact compact JSON lengths for analysis snapshots, without producing JSON.
//! Walk the Serde schema once; count punctuation, integer digits and escaped
//! string bytes directly. The counter uses nesting-depth scratch; custom
//! Serialize implementations can require additional schema-specific scratch.
use serde::{
    Serialize,
    ser::{self, Error as _},
};

type Result<T = ()> = std::result::Result<T, serde_json::Error>;

pub(super) fn size(value: &impl Serialize, limit: u64) -> Result<u64> {
    let mut counter = Counter {
        bytes: 0,
        limit,
        key: false,
    };
    value.serialize(&mut counter)?;
    Ok(counter.bytes)
}

struct Counter {
    bytes: u64,
    limit: u64,
    key: bool,
}
impl Counter {
    fn add(&mut self, n: u64) -> Result {
        self.bytes = self
            .bytes
            .checked_add(n)
            .filter(|&n| n <= self.limit)
            .ok_or_else(|| serde_json::Error::custom("serialized size exceeds limit"))?;
        Ok(())
    }
    fn value(&self) -> Result {
        if self.key {
            Err(serde_json::Error::custom("key must be a string"))
        } else {
            Ok(())
        }
    }
    fn fragment(&mut self, text: &str) -> Result {
        // Count raw UTF-8 in bulk. Only ASCII controls, quotes and backslashes
        // expand in serde_json's compact format; no escaped buffer is needed.
        self.add(text.len() as u64)?;
        fn extra(byte: u8) -> u64 {
            match byte {
                b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12 => 1,
                0..=31 => 5,
                _ => 0,
            }
        }
        fn has_zero_byte(word: u64) -> bool {
            word.wrapping_sub(0x0101_0101_0101_0101) & !word & 0x8080_8080_8080_8080 != 0
        }
        let mut chunks = text.as_bytes().chunks_exact(8);
        let mut extra_bytes = 0;
        for chunk in &mut chunks {
            let word = u64::from_ne_bytes(
                chunk
                    .try_into()
                    .expect("chunks_exact yields exactly eight bytes per size-counting chunk"),
            );
            // Safe word-at-a-time scan: UTF-8 continuation and leading bytes
            // need no escaping, and ordinary strings skip all per-byte work.
            if has_zero_byte(word & 0xe0e0_e0e0_e0e0_e0e0)
                || has_zero_byte(word ^ 0x2222_2222_2222_2222)
                || has_zero_byte(word ^ 0x5c5c_5c5c_5c5c_5c5c)
            {
                extra_bytes += chunk.iter().map(|&b| extra(b)).sum::<u64>();
            }
        }
        extra_bytes += chunks.remainder().iter().map(|&b| extra(b)).sum::<u64>();
        self.add(extra_bytes)
    }
    fn scalar(&mut self, digits: u64) -> Result {
        self.add(digits + if self.key { 2 } else { 0 })
    }
    fn compound(&mut self) -> Result<Compound<'_>> {
        self.value()?;
        self.add(2)?;
        Ok(Compound {
            counter: self,
            first: true,
        })
    }
    fn variant(&mut self, name: &str) -> Result {
        self.value()?;
        self.add(5)?; // braces, quotes and colon
        self.fragment(name)
    }
    fn float(&mut self, value: impl Serialize, finite: bool) -> Result {
        if self.key && !finite {
            return Err(serde_json::Error::custom("float key must be finite"));
        }
        // Float decimal formatting is not a digit-count operation. Delegate
        // this bounded scalar only, retaining neither strings nor containers.
        struct Digits(u64);
        impl std::io::Write for Digits {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 += bytes.len() as u64;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut digits = Digits(0);
        serde_json::to_writer(&mut digits, &value)?;
        self.scalar(digits.0)
    }
}

struct Compound<'a> {
    counter: &'a mut Counter,
    first: bool,
}
impl Compound<'_> {
    fn separator(&mut self) -> Result {
        if !self.first {
            self.counter.add(1)?;
        }
        self.first = false;
        Ok(())
    }
    fn element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result {
        self.separator()?;
        value.serialize(&mut *self.counter)
    }
    fn field<T: ?Sized + Serialize>(&mut self, key: &str, value: &T) -> Result {
        self.separator()?;
        self.counter.add(3)?; // key quotes and colon
        self.counter.fragment(key)?;
        value.serialize(&mut *self.counter)
    }
}

impl<'a> ser::Serializer for &'a mut Counter {
    type Ok = ();
    type Error = serde_json::Error;
    type SerializeSeq = Compound<'a>;
    type SerializeTuple = Compound<'a>;
    type SerializeTupleStruct = Compound<'a>;
    type SerializeTupleVariant = Compound<'a>;
    type SerializeMap = Compound<'a>;
    type SerializeStruct = Compound<'a>;
    type SerializeStructVariant = Compound<'a>;
    fn serialize_i8(self, value: i8) -> Result {
        self.scalar(
            u64::from(value.unsigned_abs().checked_ilog10().unwrap_or(0))
                + 1
                + u64::from(value < 0),
        )
    }
    fn serialize_i16(self, value: i16) -> Result {
        self.scalar(
            u64::from(value.unsigned_abs().checked_ilog10().unwrap_or(0))
                + 1
                + u64::from(value < 0),
        )
    }
    fn serialize_i32(self, value: i32) -> Result {
        self.scalar(
            u64::from(value.unsigned_abs().checked_ilog10().unwrap_or(0))
                + 1
                + u64::from(value < 0),
        )
    }
    fn serialize_i64(self, value: i64) -> Result {
        self.scalar(
            u64::from(value.unsigned_abs().checked_ilog10().unwrap_or(0))
                + 1
                + u64::from(value < 0),
        )
    }
    fn serialize_i128(self, value: i128) -> Result {
        self.scalar(
            u64::from(value.unsigned_abs().checked_ilog10().unwrap_or(0))
                + 1
                + u64::from(value < 0),
        )
    }
    fn serialize_u8(self, value: u8) -> Result {
        self.scalar(u64::from(value.checked_ilog10().unwrap_or(0)) + 1)
    }
    fn serialize_u16(self, value: u16) -> Result {
        self.scalar(u64::from(value.checked_ilog10().unwrap_or(0)) + 1)
    }
    fn serialize_u32(self, value: u32) -> Result {
        self.scalar(u64::from(value.checked_ilog10().unwrap_or(0)) + 1)
    }
    fn serialize_u64(self, value: u64) -> Result {
        self.scalar(u64::from(value.checked_ilog10().unwrap_or(0)) + 1)
    }
    fn serialize_u128(self, value: u128) -> Result {
        self.scalar(u64::from(value.checked_ilog10().unwrap_or(0)) + 1)
    }
    fn serialize_bool(self, value: bool) -> Result {
        self.scalar(if value { 4 } else { 5 })
    }
    fn serialize_f32(self, value: f32) -> Result {
        self.float(value, value.is_finite())
    }
    fn serialize_f64(self, value: f64) -> Result {
        self.float(value, value.is_finite())
    }
    fn serialize_char(self, value: char) -> Result {
        self.serialize_str(value.encode_utf8(&mut [0; 4]))
    }
    fn serialize_str(self, value: &str) -> Result {
        self.add(2)?;
        self.fragment(value)
    }
    fn serialize_bytes(self, value: &[u8]) -> Result {
        let mut seq = self.compound()?;
        for byte in value {
            seq.element(byte)?;
        }
        Ok(())
    }
    fn serialize_none(self) -> Result {
        self.serialize_unit()
    }
    fn serialize_some<T: ?Sized + Serialize>(self, value: &T) -> Result {
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result {
        self.value()?;
        self.add(4)
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result {
        self.serialize_unit()
    }
    fn serialize_unit_variant(self, _: &'static str, _: u32, variant: &'static str) -> Result {
        self.serialize_str(variant)
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(self, _: &'static str, value: &T) -> Result {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        value: &T,
    ) -> Result {
        self.variant(variant)?;
        value.serialize(self)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq> {
        self.compound()
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple> {
        self.compound()
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct> {
        self.compound()
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant> {
        self.variant(variant)?;
        self.compound()
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap> {
        self.compound()
    }
    fn serialize_struct(self, name: &'static str, _: usize) -> Result<Self::SerializeStruct> {
        // Analysis schemas have no raw JSON fields. Refuse serde_json's private
        // raw-value protocol instead of silently counting it as an object.
        if name == "$serde_json::private::RawValue" {
            return Err(serde_json::Error::custom(
                "raw JSON is not an analysis size schema",
            ));
        }
        self.compound()
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant> {
        self.variant(variant)?;
        self.compound()
    }
    fn collect_str<T: ?Sized + std::fmt::Display>(self, value: &T) -> Result {
        struct DisplayCounter<'a> {
            counter: &'a mut Counter,
            error: Option<serde_json::Error>,
        }
        impl std::fmt::Write for DisplayCounter<'_> {
            fn write_str(&mut self, text: &str) -> std::fmt::Result {
                self.counter.fragment(text).map_err(|error| {
                    self.error = Some(error);
                    std::fmt::Error
                })
            }
        }
        self.add(2)?;
        let mut writer = DisplayCounter {
            counter: self,
            error: None,
        };
        if std::fmt::write(&mut writer, format_args!("{value}")).is_err() {
            return Err(writer
                .error
                .unwrap_or_else(|| serde_json::Error::custom("display formatting failed")));
        }
        Ok(())
    }
}
impl ser::SerializeSeq for Compound<'_> {
    type Ok = ();
    type Error = serde_json::Error;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result {
        self.element(value)
    }
    fn end(self) -> Result {
        Ok(())
    }
}
impl ser::SerializeTuple for Compound<'_> {
    type Ok = ();
    type Error = serde_json::Error;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result {
        self.element(value)
    }
    fn end(self) -> Result {
        Ok(())
    }
}
impl ser::SerializeTupleStruct for Compound<'_> {
    type Ok = ();
    type Error = serde_json::Error;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result {
        self.element(value)
    }
    fn end(self) -> Result {
        Ok(())
    }
}
impl ser::SerializeTupleVariant for Compound<'_> {
    type Ok = ();
    type Error = serde_json::Error;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, value: &T) -> Result {
        self.element(value)
    }
    fn end(self) -> Result {
        Ok(())
    }
}
impl ser::SerializeStruct for Compound<'_> {
    type Ok = ();
    type Error = serde_json::Error;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, key: &'static str, value: &T) -> Result {
        self.field(key, value)
    }
    fn end(self) -> Result {
        Ok(())
    }
}
impl ser::SerializeStructVariant for Compound<'_> {
    type Ok = ();
    type Error = serde_json::Error;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, key: &'static str, value: &T) -> Result {
        self.field(key, value)
    }
    fn end(self) -> Result {
        Ok(())
    }
}
impl ser::SerializeMap for Compound<'_> {
    type Ok = ();
    type Error = serde_json::Error;
    fn serialize_key<T: ?Sized + Serialize>(&mut self, key: &T) -> Result {
        self.separator()?;
        self.counter.key = true;
        let result = key.serialize(&mut *self.counter);
        self.counter.key = false;
        result?;
        self.counter.add(1)
    }
    fn serialize_value<T: ?Sized + Serialize>(&mut self, value: &T) -> Result {
        value.serialize(&mut *self.counter)
    }
    fn end(self) -> Result {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn same(value: &impl Serialize) -> u64 {
        let bytes = serde_json::to_vec(value).unwrap();
        let actual = size(value, u64::MAX).unwrap();
        assert_eq!(actual, bytes.len() as u64, "{bytes:?}");
        assert_eq!(size(value, actual).unwrap(), actual);
        assert!(size(value, actual - 1).is_err());
        actual
    }

    #[test]
    fn structural_json_size_matches_compact_wire_shapes() {
        same(&());
        same(&true);
        same(&false);
        same(&None::<u64>);
        same(&Some(42));
        same(&i128::MIN);
        same(&i128::MAX);
        same(&u128::MAX);
        for value in [0_i64, 1, -1, 9, 10, -10, 99, 100, i64::MIN, i64::MAX] {
            same(&value);
        }
        for value in [
            0.,
            -0.,
            0.1,
            1e100,
            f64::MIN,
            f64::MAX,
            f64::NAN,
            f64::INFINITY,
        ] {
            same(&value);
        }
        for value in [0_f32, -0., 0.1, f32::MIN, f32::MAX, f32::NAN] {
            same(&value);
        }
        for value in ["", "plain", "日本語é🙂", "\"\\\n\r\t\u{8}\u{c}"] {
            same(&value);
        }
        same(&(0_u8..=127).map(char::from).collect::<String>());
        same(&'🙂');
        same(&Vec::<u8>::new());
        same(&vec![vec![1, 2], vec![], vec![3]]);
        same(&(1, false, "quoted\""));
        same(&BTreeMap::<String, String>::new());
        same(&BTreeMap::from([("\"", Some("\n")), ("日本語", None)]));
        same(&BTreeMap::from([(i128::MIN, 1), (i128::MAX, 2)]));
        same(&BTreeMap::from([(false, 1), (true, 2)]));
        same(&BTreeMap::from([('🙂', 1), ('\n', 2)]));
        same(&BTreeMap::from([(Some(1), 2)]));

        #[derive(Serialize)]
        struct Unit;
        #[derive(Serialize)]
        struct Newtype(u32);
        #[derive(Serialize)]
        struct Tuple(u32, String);
        #[derive(Serialize)]
        enum Enum {
            Unit,
            Newtype(u32),
            Tuple(u32, bool),
            Struct { renamed: String },
            EmptyTuple(),
            EmptyStruct {},
        }
        #[derive(Serialize)]
        struct Record {
            #[serde(rename = "escaped\"field")]
            name: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            skipped: Option<u32>,
            #[serde(flatten)]
            extra: BTreeMap<String, u32>,
        }
        same(&Unit);
        same(&Newtype(100));
        same(&Tuple(100, "é".into()));
        for value in [
            Enum::Unit,
            Enum::Newtype(7),
            Enum::Tuple(8, false),
            Enum::Struct {
                renamed: "\n".into(),
            },
            Enum::EmptyTuple(),
            Enum::EmptyStruct {},
        ] {
            same(&value);
        }
        same(&Record {
            name: "n".into(),
            skipped: None,
            extra: BTreeMap::new(),
        });
        same(&Record {
            name: "n".into(),
            skipped: Some(1),
            extra: BTreeMap::from([("x".into(), 2)]),
        });

        struct Bytes;
        impl Serialize for Bytes {
            fn serialize<S: ser::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                serializer.serialize_bytes(&[0, 9, 10, 99, 100, 255])
            }
        }
        same(&Bytes);
        struct Display;
        impl std::fmt::Display for Display {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("日本語\n")?;
                f.write_str(":\"")
            }
        }
        impl Serialize for Display {
            fn serialize<S: ser::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }
        same(&Display);
    }

    #[test]
    fn structural_json_size_scans_word_boundaries_and_integer_digit_boundaries() {
        for length in 0..40 {
            for at in 0..=length {
                for escaped in [
                    '\0', '\u{1f}', '\n', '\r', '\t', '\u{8}', '\u{c}', '"', '\\', 'é', '日', '🙂',
                ] {
                    let mut value = "x".repeat(length);
                    value.insert(at, escaped);
                    same(&value);
                }
            }
        }
        let mut power = 1_u128;
        for _ in 0..38 {
            for value in [power - 1, power, power + 1] {
                same(&value);
                same(&-(value as i128));
            }
            power *= 10;
        }
    }

    #[test]
    fn structural_json_size_propagates_errors_and_stops_at_limit() {
        assert!(size(&BTreeMap::from([(vec![1], 2)]), u64::MAX).is_err());
        assert!(size(&BTreeMap::from([(None::<u32>, 2)]), u64::MAX).is_err());
        assert!(
            size(
                &serde_json::value::RawValue::from_string("{}".into()).unwrap(),
                u64::MAX
            )
            .is_err()
        );
        let mut counter = Counter {
            bytes: u64::MAX,
            limit: u64::MAX,
            key: false,
        };
        assert!(counter.add(1).is_err());
        struct Failure;
        impl Serialize for Failure {
            fn serialize<S: ser::Serializer>(&self, _: S) -> std::result::Result<S::Ok, S::Error> {
                Err(S::Error::custom("intentional"))
            }
        }
        assert!(
            size(&Failure, u64::MAX)
                .unwrap_err()
                .to_string()
                .contains("intentional")
        );
        struct Observed<'a>(&'a std::cell::Cell<usize>);
        impl Serialize for Observed<'_> {
            fn serialize<S: ser::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
                self.0.set(self.0.get() + 1);
                s.serialize_str("payload")
            }
        }
        for count in [1, 16, 64, 256] {
            let visits = std::cell::Cell::new(0);
            let values: Vec<_> = (0..count).map(|_| Observed(&visits)).collect();
            assert_eq!(size(&values, u64::MAX).unwrap(), (count * 10 + 1) as u64);
            assert_eq!(visits.get(), count);
            visits.set(0);
            assert!(size(&values, 2).is_err());
            assert_eq!(visits.get(), 1);
        }
    }
}
