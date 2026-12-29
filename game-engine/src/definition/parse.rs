//! 严格 JSONC 解析与带文件位置的 JSON 读取辅助。

use std::fmt;

use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::{Map, Number, Value};

use super::{DeclarationFile, Diagnostic};

struct JsoncError {
    line: usize,
    message: String,
}

impl JsoncError {
    fn new(line: usize, message: impl Into<String>) -> Self {
        Self {
            line,
            message: message.into(),
        }
    }
}

impl fmt::Display for JsoncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// 面向声明编译的严格 JSONC 入口：拒绝语法污染与重复键，并保留行号。
pub(crate) fn parse_jsonc(file: &DeclarationFile) -> Result<Value, Diagnostic> {
    let cleaned =
        strip_jsonc(&file.source).map_err(|error| Diagnostic::at(file, "$", error.to_string()))?;
    let mut deserializer = serde_json::Deserializer::from_str(&cleaned);
    let value =
        StrictValue::deserialize(&mut deserializer).map_err(|error| parse_error(file, error))?;
    deserializer
        .end()
        .map_err(|error| parse_error(file, error))?;
    Ok(value.0)
}

fn parse_error(file: &DeclarationFile, error: serde_json::Error) -> Diagnostic {
    Diagnostic::at(file, "$", format!("JSONC 解析失败：{error}"))
}

fn strip_jsonc(input: &str) -> Result<String, JsoncError> {
    let without_comments = strip_comments(input)?;
    strip_trailing_commas(&without_comments)
}

fn strip_comments(input: &str) -> Result<String, JsoncError> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut line = 1usize;
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                out.push(ch);
                copy_string(&mut chars, &mut out, &mut line);
            }
            '/' => match chars.peek().copied() {
                Some('/') => {
                    chars.next();
                    for inner in chars.by_ref() {
                        if inner == '\n' {
                            out.push('\n');
                            line += 1;
                            break;
                        }
                    }
                }
                Some('*') => {
                    chars.next();
                    out.push(' ');
                    out.push(' ');
                    let start_line = line;
                    if !copy_block_comment(&mut chars, &mut out, &mut line) {
                        return Err(JsoncError::new(start_line, "块注释未闭合"));
                    }
                }
                _ => out.push('/'),
            },
            _ => {
                out.push(ch);
                if ch == '\n' {
                    line += 1;
                }
            }
        }
    }
    Ok(out)
}

fn copy_string(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    out: &mut String,
    line: &mut usize,
) {
    while let Some(inner) = chars.next() {
        out.push(inner);
        if inner == '\n' {
            *line += 1;
        }
        if inner == '\\' {
            if let Some(escaped) = chars.next() {
                out.push(escaped);
                if escaped == '\n' {
                    *line += 1;
                }
            }
        } else if inner == '"' {
            break;
        }
    }
}

fn copy_block_comment(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    out: &mut String,
    line: &mut usize,
) -> bool {
    let mut previous = '\0';
    for inner in chars.by_ref() {
        if inner == '\n' {
            out.push('\n');
            *line += 1;
        } else if inner == '\r' {
            out.push('\r');
        } else {
            out.push(' ');
        }
        if previous == '*' && inner == '/' {
            return true;
        }
        previous = inner;
    }
    false
}

fn strip_trailing_commas(input: &str) -> Result<String, JsoncError> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut line = 1usize;
    let mut previous_significant = None;
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                out.push(ch);
                previous_significant = Some('"');
                copy_string(&mut chars, &mut out, &mut line);
            }
            ',' => {
                let next = chars.clone().find(|candidate| !candidate.is_whitespace());
                if matches!(next, Some('}') | Some(']')) {
                    let empty = matches!(
                        previous_significant,
                        None | Some('{') | Some('[') | Some(',') | Some(':')
                    );
                    if empty {
                        return Err(JsoncError::new(line, "逗号前缺少元素"));
                    }
                } else {
                    out.push(ch);
                    previous_significant = Some(',');
                }
            }
            _ => {
                out.push(ch);
                if ch == '\n' {
                    line += 1;
                }
                if !ch.is_whitespace() {
                    previous_significant = Some(ch);
                }
            }
        }
    }
    Ok(out)
}

struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(StrictVisitor)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = StrictValue;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::Number(value.into())))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::Number(value.into())))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Number::from_f64(value)
            .map(|number| StrictValue(Value::Number(number)))
            .ok_or_else(|| E::custom("非法 JSON 数字"))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::String(value.to_owned())))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::String(value)))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::Null))
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::new();
        while let Some(StrictValue(value)) = sequence.next_element()? {
            values.push(value);
        }
        Ok(StrictValue(Value::Array(values)))
    }

    fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut object = Map::new();
        while let Some(key) = access.next_key::<String>()? {
            if object.contains_key(&key) {
                return Err(de::Error::custom(format!("重复对象键 {key:?}")));
            }
            let StrictValue(value) = access.next_value()?;
            object.insert(key, value);
        }
        Ok(StrictValue(Value::Object(object)))
    }
}

pub(crate) fn field_path(base: &str, key: &str) -> String {
    if base.is_empty() {
        key.to_string()
    } else {
        format!("{base}.{key}")
    }
}

pub(crate) struct FileCtx<'a> {
    pub(crate) file: &'a DeclarationFile,
}

impl<'a> FileCtx<'a> {
    pub(crate) fn new(file: &'a DeclarationFile) -> Self {
        Self { file }
    }

    pub(crate) fn err(&self, field: impl Into<String>, message: impl Into<String>) -> Diagnostic {
        Diagnostic::at(self.file, field, message)
    }

    pub(crate) fn object<'v>(
        &self,
        value: &'v Value,
        path: &str,
    ) -> Result<&'v Map<String, Value>, Diagnostic> {
        value
            .as_object()
            .ok_or_else(|| self.err(path, "应为 JSON 对象"))
    }

    pub(crate) fn array<'v>(
        &self,
        value: &'v Value,
        path: &str,
    ) -> Result<&'v Vec<Value>, Diagnostic> {
        value
            .as_array()
            .ok_or_else(|| self.err(path, "应为 JSON 数组"))
    }

    pub(crate) fn check_keys(
        &self,
        object: &Map<String, Value>,
        base: &str,
        allowed: &[&str],
    ) -> Result<(), Diagnostic> {
        for key in object.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(self.err(field_path(base, key), format!("未知字段 {key}")));
            }
        }
        Ok(())
    }

    pub(crate) fn value<'v>(
        &self,
        object: &'v Map<String, Value>,
        base: &str,
        key: &str,
    ) -> Result<(&'v Value, String), Diagnostic> {
        let path = field_path(base, key);
        match object.get(key) {
            Some(value) => Ok((value, path)),
            None => Err(self.err(path, format!("缺少必填字段 {key}"))),
        }
    }

    pub(crate) fn string<'v>(
        &self,
        object: &'v Map<String, Value>,
        base: &str,
        key: &str,
    ) -> Result<&'v str, Diagnostic> {
        let (value, path) = self.value(object, base, key)?;
        self.str_value(value, &path)
    }

    pub(crate) fn bool(
        &self,
        object: &Map<String, Value>,
        base: &str,
        key: &str,
    ) -> Result<bool, Diagnostic> {
        let (value, path) = self.value(object, base, key)?;
        self.bool_value(value, &path)
    }

    pub(crate) fn u32(
        &self,
        object: &Map<String, Value>,
        base: &str,
        key: &str,
    ) -> Result<u32, Diagnostic> {
        let (value, path) = self.value(object, base, key)?;
        self.u32_value(value, &path)
    }

    pub(crate) fn i32(
        &self,
        object: &Map<String, Value>,
        base: &str,
        key: &str,
    ) -> Result<i32, Diagnostic> {
        let (value, path) = self.value(object, base, key)?;
        self.i32_value(value, &path)
    }

    pub(crate) fn str_value<'v>(
        &self,
        value: &'v Value,
        path: &str,
    ) -> Result<&'v str, Diagnostic> {
        value.as_str().ok_or_else(|| self.err(path, "应为字符串"))
    }

    pub(crate) fn bool_value(&self, value: &Value, path: &str) -> Result<bool, Diagnostic> {
        value.as_bool().ok_or_else(|| self.err(path, "应为 bool"))
    }

    pub(crate) fn u32_value(&self, value: &Value, path: &str) -> Result<u32, Diagnostic> {
        value
            .as_u64()
            .and_then(|number| u32::try_from(number).ok())
            .ok_or_else(|| self.err(path, "应为 u32 整数"))
    }

    pub(crate) fn i32_value(&self, value: &Value, path: &str) -> Result<i32, Diagnostic> {
        value
            .as_i64()
            .and_then(|number| i32::try_from(number).ok())
            .ok_or_else(|| self.err(path, "应为 i32 整数"))
    }
}
