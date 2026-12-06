//! Canonical keys from typed Serde events, before any JSON representation.
//! Struct/newtype identities identify metadata; field names and tuple shapes
//! never decide whether a number is an identity or a source coordinate.
use crate::diagnostics::{FileId, Span};
use serde::{Serialize, ser::*};

#[derive(Clone, Copy, Default)]
pub(super) struct Mode {
    pub spans: bool,
    pub ids: bool,
    pub headers: bool,
    pub initializers: bool,
    pub collect_spans: bool,
}

pub(super) fn encode(value: &impl Serialize, mode: Mode) -> (Vec<u8>, Vec<Span>) {
    let mut writer = Writer {
        bytes: Vec::new(),
        spans: Vec::new(),
        mode,
    };
    value
        .serialize(&mut writer)
        .expect("canonical typed syntax");
    (writer.bytes, writer.spans)
}

struct Writer {
    bytes: Vec<u8>,
    spans: Vec<Span>,
    mode: Mode,
}
impl Writer {
    fn tag(&mut self, tag: u8) {
        #[cfg(test)]
        EVENTS.set(EVENTS.get() + 1);
        self.bytes.push(tag);
    }
    fn number(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }
    fn text(&mut self, value: &str) {
        self.number(value.len() as u64);
        self.bytes.extend_from_slice(value.as_bytes());
    }
}
type Error = serde::de::value::Error;
struct Compound<'a> {
    writer: &'a mut Writer,
    span: Option<[u64; 5]>,
    map: Option<Vec<(Vec<u8>, Vec<Span>)>>,
    start: usize,
    span_start: usize,
}
impl<'a> Compound<'a> {
    fn new(writer: &'a mut Writer) -> Self {
        let start = writer.bytes.len();
        Self {
            writer,
            span: None,
            map: None,
            start,
            span_start: 0,
        }
    }
    fn element<T: ?Sized + Serialize>(&mut self, value: &T) -> Result<(), Error> {
        value.serialize(&mut *self.writer)
    }
    fn finish(self) {
        if let Some(values) = self.span {
            if self.writer.mode.collect_spans {
                self.writer.spans.push(Span {
                    file_id: FileId(values[0] as u32),
                    start: values[1] as usize,
                    end: values[2] as usize,
                    line: values[3] as usize,
                    col: values[4] as usize,
                });
            }
            if self.writer.mode.spans {
                for value in values {
                    self.writer.number(value);
                }
            }
        }
        if let Some(mut entries) = self.map {
            entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            for (entry, spans) in entries {
                self.writer.bytes.extend_from_slice(&entry);
                self.writer.spans.extend(spans);
            }
        }
        self.writer.tag(0);
    }
}
macro_rules! integer {
    ($($method:ident($ty:ty) => $tag:expr),*) => { $(fn $method(self, value: $ty) -> Result<(), Error> { self.tag($tag); self.bytes.extend_from_slice(&value.to_le_bytes()); Ok(()) })* };
}
impl<'a> Serializer for &'a mut Writer {
    type Ok = ();
    type Error = Error;
    type SerializeSeq = Compound<'a>;
    type SerializeTuple = Compound<'a>;
    type SerializeTupleStruct = Compound<'a>;
    type SerializeTupleVariant = Compound<'a>;
    type SerializeMap = Compound<'a>;
    type SerializeStruct = Compound<'a>;
    type SerializeStructVariant = Compound<'a>;
    integer!(serialize_i8(i8)=>1,serialize_i16(i16)=>2,serialize_i32(i32)=>3,serialize_i64(i64)=>4,serialize_i128(i128)=>5,serialize_u8(u8)=>6,serialize_u16(u16)=>7,serialize_u32(u32)=>8,serialize_u64(u64)=>9,serialize_u128(u128)=>10);
    fn serialize_bool(self, v: bool) -> Result<(), Error> {
        self.tag(11);
        self.tag(u8::from(v));
        Ok(())
    }
    fn serialize_f32(self, v: f32) -> Result<(), Error> {
        self.tag(12);
        self.bytes.extend_from_slice(&v.to_bits().to_le_bytes());
        Ok(())
    }
    fn serialize_f64(self, v: f64) -> Result<(), Error> {
        self.tag(13);
        self.bytes.extend_from_slice(&v.to_bits().to_le_bytes());
        Ok(())
    }
    fn serialize_char(self, v: char) -> Result<(), Error> {
        self.tag(14);
        self.number(v as u64);
        Ok(())
    }
    fn serialize_str(self, v: &str) -> Result<(), Error> {
        self.tag(15);
        self.text(v);
        Ok(())
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<(), Error> {
        self.tag(16);
        self.number(v.len() as u64);
        self.bytes.extend_from_slice(v);
        Ok(())
    }
    fn serialize_none(self) -> Result<(), Error> {
        self.tag(17);
        Ok(())
    }
    fn serialize_some<T: ?Sized + Serialize>(self, v: &T) -> Result<(), Error> {
        self.tag(18);
        v.serialize(self)
    }
    fn serialize_unit(self) -> Result<(), Error> {
        self.tag(19);
        Ok(())
    }
    fn serialize_unit_struct(self, name: &'static str) -> Result<(), Error> {
        self.tag(20);
        self.text(name);
        Ok(())
    }
    fn serialize_unit_variant(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
    ) -> Result<(), Error> {
        self.tag(21);
        self.text(name);
        self.text(variant);
        Ok(())
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        name: &'static str,
        v: &T,
    ) -> Result<(), Error> {
        self.tag(22);
        self.text(name);
        if self.mode.ids
            || !matches!(
                name,
                "willow::parser::ExprId" | "willow::parser::PatternId" | "willow::parser::BodyId"
            )
        {
            v.serialize(self)?;
        }
        Ok(())
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        v: &T,
    ) -> Result<(), Error> {
        self.tag(23);
        self.text(name);
        self.text(variant);
        v.serialize(self)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Error> {
        self.tag(24);
        Ok(Compound::new(self))
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Error> {
        self.tag(25);
        Ok(Compound::new(self))
    }
    fn serialize_tuple_struct(
        self,
        name: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, Error> {
        self.tag(26);
        self.text(name);
        Ok(Compound::new(self))
    }
    fn serialize_tuple_variant(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, Error> {
        self.tag(27);
        self.text(name);
        self.text(variant);
        Ok(Compound::new(self))
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Error> {
        self.tag(28);
        let mut c = Compound::new(self);
        c.map = Some(Vec::new());
        Ok(c)
    }
    fn serialize_struct(
        self,
        name: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStruct, Error> {
        self.tag(29);
        self.text(name);
        let mut c = Compound::new(self);
        if name == "willow::diagnostics::Span" {
            c.span = Some([0; 5]);
        }
        Ok(c)
    }
    fn serialize_struct_variant(
        self,
        name: &'static str,
        _: u32,
        variant: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, Error> {
        self.tag(30);
        self.text(name);
        self.text(variant);
        Ok(Compound::new(self))
    }
}
macro_rules! sequence {
    ($trait:ident,$method:ident) => {
        impl $trait for Compound<'_> {
            type Ok = ();
            type Error = Error;
            fn $method<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Error> {
                self.element(v)
            }
            fn end(self) -> Result<(), Error> {
                self.finish();
                Ok(())
            }
        }
    };
}
sequence!(SerializeSeq, serialize_element);
sequence!(SerializeTuple, serialize_element);
sequence!(SerializeTupleStruct, serialize_field);
sequence!(SerializeTupleVariant, serialize_field);
impl SerializeStruct for Compound<'_> {
    type Ok = ();
    type Error = Error;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        name: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        if let Some(fields) = &mut self.span {
            let index = match name {
                "file_id" => 0,
                "start" => 1,
                "end" => 2,
                "line" => 3,
                "col" => 4,
                _ => return Err(serde::ser::Error::custom("unknown Span field")),
            };
            fields[index] = value.serialize(Number)?;
        } else if !(self.writer.mode.headers && matches!(name, "body" | "default_body")
            || self.writer.mode.initializers && name == "initializer")
        {
            self.writer.tag(31);
            self.writer.text(name);
            self.element(value)?;
        }
        Ok(())
    }
    fn end(self) -> Result<(), Error> {
        self.finish();
        Ok(())
    }
}
impl SerializeStructVariant for Compound<'_> {
    type Ok = ();
    type Error = Error;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        name: &'static str,
        v: &T,
    ) -> Result<(), Error> {
        SerializeStruct::serialize_field(self, name, v)
    }
    fn end(self) -> Result<(), Error> {
        self.finish();
        Ok(())
    }
}
impl SerializeMap for Compound<'_> {
    type Ok = ();
    type Error = Error;
    fn serialize_key<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Error> {
        self.start = self.writer.bytes.len();
        self.span_start = self.writer.spans.len();
        let ids = self.writer.mode.ids;
        self.writer.mode.ids = true;
        let result = self.element(v);
        self.writer.mode.ids = ids;
        result
    }
    fn serialize_value<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Error> {
        self.element(v)?;
        let entry = self.writer.bytes.split_off(self.start);
        let spans = self.writer.spans.split_off(self.span_start);
        self.map
            .as_mut()
            .expect("SerializeMap is constructed with a map-entry buffer")
            .push((entry, spans));
        Ok(())
    }
    fn end(self) -> Result<(), Error> {
        self.finish();
        Ok(())
    }
}
pub(super) struct Number;

impl Serializer for Number {
    type Ok = u64;
    type Error = Error;
    type SerializeSeq = Impossible<u64, Error>;
    type SerializeTuple = Impossible<u64, Error>;
    type SerializeTupleStruct = Impossible<u64, Error>;
    type SerializeTupleVariant = Impossible<u64, Error>;
    type SerializeMap = Impossible<u64, Error>;
    type SerializeStruct = Impossible<u64, Error>;
    type SerializeStructVariant = Impossible<u64, Error>;
    fn serialize_bool(self, v: bool) -> Result<u64, Error> {
        let _ = v;
        Err(serde::ser::Error::custom(
            "Span expects unsigned coordinates",
        ))
    }
    fn serialize_i8(self, v: i8) -> Result<u64, Error> {
        let _ = v;
        Err(serde::ser::Error::custom(
            "Span expects unsigned coordinates",
        ))
    }
    fn serialize_i16(self, v: i16) -> Result<u64, Error> {
        let _ = v;
        Err(serde::ser::Error::custom(
            "Span expects unsigned coordinates",
        ))
    }
    fn serialize_i32(self, v: i32) -> Result<u64, Error> {
        let _ = v;
        Err(serde::ser::Error::custom(
            "Span expects unsigned coordinates",
        ))
    }
    fn serialize_i64(self, v: i64) -> Result<u64, Error> {
        let _ = v;
        Err(serde::ser::Error::custom(
            "Span expects unsigned coordinates",
        ))
    }
    fn serialize_i128(self, v: i128) -> Result<u64, Error> {
        let _ = v;
        Err(serde::ser::Error::custom(
            "Span expects unsigned coordinates",
        ))
    }
    fn serialize_u8(self, v: u8) -> Result<u64, Error> {
        let _ = v;
        Err(serde::ser::Error::custom(
            "Span expects unsigned coordinates",
        ))
    }
    fn serialize_u16(self, v: u16) -> Result<u64, Error> {
        let _ = v;
        Err(serde::ser::Error::custom(
            "Span expects unsigned coordinates",
        ))
    }
    fn serialize_u32(self, v: u32) -> Result<u64, Error> {
        Ok(v as u64)
    }
    fn serialize_u64(self, v: u64) -> Result<u64, Error> {
        Ok(v)
    }
    fn serialize_u128(self, v: u128) -> Result<u64, Error> {
        let _ = v;
        Err(serde::ser::Error::custom(
            "Span expects unsigned coordinates",
        ))
    }
    fn serialize_f32(self, v: f32) -> Result<u64, Error> {
        let _ = v;
        Err(serde::ser::Error::custom(
            "Span expects unsigned coordinates",
        ))
    }
    fn serialize_f64(self, v: f64) -> Result<u64, Error> {
        let _ = v;
        Err(serde::ser::Error::custom(
            "Span expects unsigned coordinates",
        ))
    }
    fn serialize_char(self, v: char) -> Result<u64, Error> {
        let _ = v;
        Err(serde::ser::Error::custom(
            "Span expects unsigned coordinates",
        ))
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<u64, Error> {
        v.serialize(self)
    }
    fn serialize_str(self, _v: &str) -> Result<u64, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
    fn serialize_bytes(self, _v: &[u8]) -> Result<u64, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
    fn serialize_none(self) -> Result<u64, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
    fn serialize_unit(self) -> Result<u64, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<u64, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
    ) -> Result<u64, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
    fn serialize_some<T: ?Sized + Serialize>(self, _value: &T) -> Result<u64, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        _name: &'static str,
        _index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<u64, Error> {
        Err(serde::ser::Error::custom("invalid Span coordinate"))
    }
}

#[cfg(test)]
thread_local! { pub(super) static EVENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
