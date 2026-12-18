//! Typed coordinate transport for persisted artifacts. Only Span's Serialize
//! identity triggers relocation; an arbitrary object with coordinate-like keys
//! remains ordinary data.
use crate::diagnostics::{FileId, Span};
use serde::{Serialize, ser::*};

#[derive(Clone, Copy)]
pub(super) enum Ids<'a> {
    Keep,
    Erase,
    Rebind(&'a dyn Fn(&'static str, u64) -> u64),
}
pub(super) struct Mapped<'a, T: ?Sized> {
    pub value: &'a T,
    pub map: &'a dyn Fn(Span) -> Option<Span>,
    pub ids: Ids<'a>,
    pub tag_spans: bool,
}
impl<T: ?Sized + Serialize> Serialize for Mapped<'_, T> {
    fn serialize<S: Serializer>(&self, inner: S) -> Result<S::Ok, S::Error> {
        self.value.serialize(Transform {
            inner,
            map: self.map,
            ids: self.ids,
            tag_spans: self.tag_spans,
        })
    }
}
struct Transform<'a, S> {
    inner: S,
    map: &'a dyn Fn(Span) -> Option<Span>,
    ids: Ids<'a>,
    tag_spans: bool,
}
struct Compound<'a, S> {
    inner: S,
    map: &'a dyn Fn(Span) -> Option<Span>,
    ids: Ids<'a>,
    tag_spans: bool,
}
enum Struct<'a, S: Serializer> {
    Normal(Compound<'a, S::SerializeStruct>),
    Span {
        inner: S,
        map: &'a dyn Fn(Span) -> Option<Span>,
        fields: [u64; 5],
        tag_spans: bool,
    },
}
impl<'a, S: Serializer> Serializer for Transform<'a, S> {
    type Ok = S::Ok;
    type Error = S::Error;
    type SerializeSeq = Compound<'a, S::SerializeSeq>;
    type SerializeTuple = Compound<'a, S::SerializeTuple>;
    type SerializeTupleStruct = Compound<'a, S::SerializeTupleStruct>;
    type SerializeTupleVariant = Compound<'a, S::SerializeTupleVariant>;
    type SerializeMap = Compound<'a, S::SerializeMap>;
    type SerializeStructVariant = Compound<'a, S::SerializeStructVariant>;
    type SerializeStruct = Struct<'a, S>;
    fn serialize_bool(self, v: bool) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_bool(v)
    }
    fn serialize_i8(self, v: i8) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_i8(v)
    }
    fn serialize_i16(self, v: i16) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_i16(v)
    }
    fn serialize_i32(self, v: i32) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_i32(v)
    }
    fn serialize_i64(self, v: i64) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_i64(v)
    }
    fn serialize_i128(self, v: i128) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_i128(v)
    }
    fn serialize_u8(self, v: u8) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_u8(v)
    }
    fn serialize_u16(self, v: u16) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_u16(v)
    }
    fn serialize_u32(self, v: u32) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_u32(v)
    }
    fn serialize_u64(self, v: u64) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_u64(v)
    }
    fn serialize_u128(self, v: u128) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_u128(v)
    }
    fn serialize_f32(self, v: f32) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_f32(v)
    }
    fn serialize_f64(self, v: f64) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_f64(v)
    }
    fn serialize_char(self, v: char) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_char(v)
    }
    fn serialize_str(self, v: &str) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_str(v)
    }
    fn serialize_bytes(self, v: &[u8]) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_bytes(v)
    }
    fn serialize_none(self) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_none()
    }
    fn serialize_unit(self) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_unit()
    }
    fn serialize_unit_struct(self, name: &'static str) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_unit_struct(name)
    }
    fn serialize_unit_variant(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
    ) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_unit_variant(name, index, variant)
    }
    fn serialize_some<T: ?Sized + Serialize>(self, v: &T) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_some(&Mapped {
            value: v,
            map: self.map,
            ids: self.ids,
            tag_spans: self.tag_spans,
        })
    }
    fn serialize_newtype_struct<T: ?Sized + Serialize>(
        self,
        name: &'static str,
        v: &T,
    ) -> Result<Self::Ok, Self::Error> {
        if !matches!(self.ids, Ids::Keep)
            && matches!(
                name,
                "willow::parser::ExprId" | "willow::parser::BodyId" | "willow::parser::PatternId"
            )
        {
            if let Ids::Rebind(rebind) = self.ids {
                let raw = serde_json::to_value(v)
                    .map_err(S::Error::custom)?
                    .as_u64()
                    .ok_or_else(|| S::Error::custom("invalid syntax identity"))?;
                return self
                    .inner
                    .serialize_newtype_struct(name, &rebind(name, raw));
            }
            return self.inner.serialize_unit();
        }
        self.inner.serialize_newtype_struct(
            name,
            &Mapped {
                value: v,
                map: self.map,
                ids: self.ids,
                tag_spans: self.tag_spans,
            },
        )
    }
    fn serialize_newtype_variant<T: ?Sized + Serialize>(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
        v: &T,
    ) -> Result<Self::Ok, Self::Error> {
        self.inner.serialize_newtype_variant(
            name,
            index,
            variant,
            &Mapped {
                value: v,
                map: self.map,
                ids: self.ids,
                tag_spans: self.tag_spans,
            },
        )
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        Ok(Compound {
            inner: self.inner.serialize_seq(len)?,
            map: self.map,
            ids: self.ids,
            tag_spans: self.tag_spans,
        })
    }
    fn serialize_tuple(self, len: usize) -> Result<Self::SerializeTuple, Self::Error> {
        Ok(Compound {
            inner: self.inner.serialize_tuple(len)?,
            map: self.map,
            ids: self.ids,
            tag_spans: self.tag_spans,
        })
    }
    fn serialize_tuple_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        Ok(Compound {
            inner: self.inner.serialize_tuple_struct(name, len)?,
            map: self.map,
            ids: self.ids,
            tag_spans: self.tag_spans,
        })
    }
    fn serialize_tuple_variant(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        Ok(Compound {
            inner: self
                .inner
                .serialize_tuple_variant(name, index, variant, len)?,
            map: self.map,
            ids: self.ids,
            tag_spans: self.tag_spans,
        })
    }
    fn serialize_map(self, len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        Ok(Compound {
            inner: self.inner.serialize_map(len)?,
            map: self.map,
            ids: self.ids,
            tag_spans: self.tag_spans,
        })
    }
    fn serialize_struct_variant(
        self,
        name: &'static str,
        index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        Ok(Compound {
            inner: self
                .inner
                .serialize_struct_variant(name, index, variant, len)?,
            map: self.map,
            ids: self.ids,
            tag_spans: self.tag_spans,
        })
    }
    fn serialize_struct(
        self,
        name: &'static str,
        len: usize,
    ) -> Result<Self::SerializeStruct, Self::Error> {
        if name == "willow::diagnostics::Span" {
            Ok(Struct::Span {
                inner: self.inner,
                map: self.map,
                fields: [0; 5],
                tag_spans: self.tag_spans,
            })
        } else {
            Ok(Struct::Normal(Compound {
                inner: self.inner.serialize_struct(name, len)?,
                map: self.map,
                ids: self.ids,
                tag_spans: self.tag_spans,
            }))
        }
    }
}
impl<S: SerializeSeq> SerializeSeq for Compound<'_, S> {
    type Ok = S::Ok;
    type Error = S::Error;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Self::Error> {
        self.inner.serialize_element(&Mapped {
            value: v,
            map: self.map,
            ids: self.ids,
            tag_spans: self.tag_spans,
        })
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.inner.end()
    }
}
impl<S: SerializeTuple> SerializeTuple for Compound<'_, S> {
    type Ok = S::Ok;
    type Error = S::Error;
    fn serialize_element<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Self::Error> {
        self.inner.serialize_element(&Mapped {
            value: v,
            map: self.map,
            ids: self.ids,
            tag_spans: self.tag_spans,
        })
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.inner.end()
    }
}
impl<S: SerializeTupleStruct> SerializeTupleStruct for Compound<'_, S> {
    type Ok = S::Ok;
    type Error = S::Error;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Self::Error> {
        self.inner.serialize_field(&Mapped {
            value: v,
            map: self.map,
            ids: self.ids,
            tag_spans: self.tag_spans,
        })
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.inner.end()
    }
}
impl<S: SerializeTupleVariant> SerializeTupleVariant for Compound<'_, S> {
    type Ok = S::Ok;
    type Error = S::Error;
    fn serialize_field<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Self::Error> {
        self.inner.serialize_field(&Mapped {
            value: v,
            map: self.map,
            ids: self.ids,
            tag_spans: self.tag_spans,
        })
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.inner.end()
    }
}
impl<S: SerializeMap> SerializeMap for Compound<'_, S> {
    type Ok = S::Ok;
    type Error = S::Error;
    fn serialize_key<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Self::Error> {
        self.inner.serialize_key(&Mapped {
            value: v,
            map: self.map,
            ids: match self.ids {
                Ids::Erase => Ids::Keep,
                other => other,
            },
            tag_spans: self.tag_spans,
        })
    }
    fn serialize_value<T: ?Sized + Serialize>(&mut self, v: &T) -> Result<(), Self::Error> {
        self.inner.serialize_value(&Mapped {
            value: v,
            map: self.map,
            ids: self.ids,
            tag_spans: self.tag_spans,
        })
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.inner.end()
    }
}
impl<S: SerializeStructVariant> SerializeStructVariant for Compound<'_, S> {
    type Ok = S::Ok;
    type Error = S::Error;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        v: &T,
    ) -> Result<(), Self::Error> {
        self.inner.serialize_field(
            key,
            &Mapped {
                value: v,
                map: self.map,
                ids: self.ids,
                tag_spans: self.tag_spans,
            },
        )
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.inner.end()
    }
}
impl<S: Serializer> SerializeStruct for Struct<'_, S> {
    type Ok = S::Ok;
    type Error = S::Error;
    fn serialize_field<T: ?Sized + Serialize>(
        &mut self,
        key: &'static str,
        v: &T,
    ) -> Result<(), Self::Error> {
        match self {
            Self::Normal(c) => c.inner.serialize_field(
                key,
                &Mapped {
                    value: v,
                    map: c.map,
                    ids: c.ids,
                    tag_spans: c.tag_spans,
                },
            ),
            Self::Span { fields, .. } => {
                let index = match key {
                    "file_id" => 0,
                    "start" => 1,
                    "end" => 2,
                    "line" => 3,
                    "col" => 4,
                    _ => return Err(serde::ser::Error::custom("unknown Span field")),
                };
                fields[index] = v
                    .serialize(super::key::Number)
                    .map_err(serde::ser::Error::custom)?;
                Ok(())
            }
        }
    }
    fn end(self) -> Result<Self::Ok, Self::Error> {
        match self {
            Self::Normal(c) => c.inner.end(),
            Self::Span {
                inner,
                map,
                fields: v,
                tag_spans,
            } => {
                let span = Span {
                    file_id: FileId(v[0] as u32),
                    start: v[1] as usize,
                    end: v[2] as usize,
                    line: v[3] as usize,
                    col: v[4] as usize,
                };
                match map(span) {
                    Some(span) if tag_spans => {
                        let mut map = inner.serialize_map(Some(1))?;
                        map.serialize_entry(super::SPAN_TAG, &span)?;
                        map.end()
                    }
                    Some(span) => span.serialize(inner),
                    None => inner.serialize_bool(true),
                }
            }
        }
    }
}
