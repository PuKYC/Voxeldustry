use game_engine::rules::{
    split_code_prefix, Action, BuildDiagnostic, BuildErrors, DiagnosticCode, DiagnosticLocation,
    Program, Rule, Trigger, MAX_TICKS,
};
use serde::de::{value::MapAccessDeserializer, DeserializeOwned, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::collections::BTreeMap;

// serde 的普通结构体同时接受数组；通过 map 转发保留重复键和行列诊断。
macro_rules! object {
    ($name:ident) => {
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct Object;
                impl<'de> Visitor<'de> for Object {
                    type Value = $name;
                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("object")
                    }
                    fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<$name, M::Error> {
                        $name::deserialize(MapAccessDeserializer::new(map))
                    }
                }
                d.deserialize_map(Object)
            }
        }
    };
}

#[derive(Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub(super) struct Override {
    pub target: String,
    pub set: Fields,
}
object!(Override);

#[derive(Deserialize, Default, PartialEq)]
#[serde(remote = "Self", deny_unknown_fields)]
pub(super) struct Fields {
    #[serde(default, deserialize_with = "present")]
    pub enabled: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    pub interval_ticks: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    pub damage_amount: Option<i32>,
}
object!(Fields);

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

impl Fields {
    pub fn validate(&self) -> Result<(), String> {
        let errors = self.diagnostics();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.to_string())
        }
    }

    pub fn diagnostics(&self) -> BuildErrors {
        let mut errors = BuildErrors::new();
        if *self == Self::default() {
            errors.push(
                BuildDiagnostic::new(DiagnosticCode::InvalidRange, "set 不能为空")
                    .with_field("set")
                    .with_expected("至少设置一个字段")
                    .with_actual("{}"),
            );
        }
        if let Some(value) = self.interval_ticks {
            if !(1..=MAX_TICKS).contains(&value) {
                errors.push(
                    BuildDiagnostic::new(
                        DiagnosticCode::InvalidRange,
                        format!("interval_ticks 必须在 1..={MAX_TICKS}"),
                    )
                    .with_field("interval_ticks")
                    .with_expected(format!("1..={MAX_TICKS}"))
                    .with_actual(value.to_string()),
                );
            }
        }
        if let Some(value) = self.damage_amount {
            if value <= 0 {
                errors.push(
                    BuildDiagnostic::new(DiagnosticCode::InvalidRange, "damage_amount 必须为正")
                        .with_field("damage_amount")
                        .with_expected("> 0")
                        .with_actual(value.to_string()),
                );
            }
        }
        errors
    }
}

#[derive(Debug, Clone)]
pub(super) struct SourcedRule {
    pub rule: Rule,
    pub location: DiagnosticLocation,
    pub field_locations: BTreeMap<&'static str, DiagnosticLocation>,
}

#[derive(Debug, Clone)]
pub(super) struct SourcedOverride {
    pub patch: Override,
    pub location: DiagnosticLocation,
    pub set_location: DiagnosticLocation,
    pub field_locations: BTreeMap<&'static str, DiagnosticLocation>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct ParsedDocument {
    pub definitions: Vec<SourcedRule>,
    pub overrides: Vec<SourcedOverride>,
}

fn escape_pointer(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

fn child_pointer(base: &str, segment: &str) -> String {
    format!("{base}/{}", escape_pointer(segment))
}

fn path_pointer(path: &serde_path_to_error::Path, base: &str) -> String {
    let mut pointer = base.to_string();
    for segment in path {
        match segment {
            serde_path_to_error::Segment::Seq { index } => {
                pointer.push_str(&format!("/{index}"));
            }
            serde_path_to_error::Segment::Map { key }
            | serde_path_to_error::Segment::Enum { variant: key } => {
                pointer = child_pointer(&pointer, key);
            }
            serde_path_to_error::Segment::Unknown => pointer.push_str("/?"),
        }
    }
    pointer
}

fn strip_json_location(message: &str) -> String {
    message
        .rfind(" at line ")
        .map_or(message, |index| &message[..index])
        .to_string()
}

fn line_of(lines: &BTreeMap<String, u32>, pointer: &str) -> Option<u32> {
    let mut current = pointer;
    loop {
        if let Some(line) = lines.get(current) {
            return Some(*line);
        }
        let Some(index) = current.rfind('/') else {
            return lines.get("").copied();
        };
        current = &current[..index];
    }
}

fn location_at(
    owner: &str,
    path: &str,
    package_order: u32,
    pointer: &str,
    lines: &BTreeMap<String, u32>,
) -> DiagnosticLocation {
    let mut location =
        DiagnosticLocation::new(owner, path, pointer).with_package_order(package_order);
    if let Some(line) = line_of(lines, pointer) {
        location = location.with_line(line);
    }
    location
}

fn field_location(
    owner: &str,
    path: &str,
    package_order: u32,
    base: &str,
    field: &str,
    lines: &BTreeMap<String, u32>,
) -> DiagnosticLocation {
    let pointer = match field {
        "" => base.to_string(),
        field if field.starts_with('/') => format!("{base}{field}"),
        field => child_pointer(base, field),
    };
    location_at(owner, path, package_order, &pointer, lines)
}

fn value_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a Value> {
    let mut current = value;
    for segment in pointer.split('/').filter(|segment| !segment.is_empty()) {
        let segment = segment.replace("~1", "/").replace("~0", "~");
        current = match current {
            Value::Object(map) => map.get(&segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn actual_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn fallback_code(pointer: &str) -> DiagnosticCode {
    if pointer.ends_with("/when/attribute") || pointer.ends_with("/attribute") {
        DiagnosticCode::UnknownFact
    } else if pointer.ends_with("/phase") {
        DiagnosticCode::BadPhase
    } else {
        DiagnosticCode::InvalidRange
    }
}

fn deserialize_at<T: DeserializeOwned>(
    owner: &str,
    path: &str,
    package_order: u32,
    base_pointer: &str,
    value: &Value,
    lines: &BTreeMap<String, u32>,
) -> Result<T, BuildDiagnostic> {
    let serialized = serde_json::to_string(value).expect("JSON value serializes");
    let mut deserializer = serde_json::Deserializer::from_str(&serialized);
    let parsed = serde_path_to_error::deserialize::<_, T>(&mut deserializer);
    let typed = match parsed {
        Ok(typed) => typed,
        Err(error) => {
            let relative = path_pointer(error.path(), "");
            let inner = error.into_inner().to_string();
            let raw = strip_json_location(&inner);
            let (code, message) = match split_code_prefix(&raw) {
                Some((code, rest)) => (code, rest.to_string()),
                None => (fallback_code(&relative), raw),
            };
            let pointer = if relative.is_empty() {
                base_pointer.to_string()
            } else {
                format!("{base_pointer}{relative}")
            };
            let actual = value_at(value, &relative).map(actual_text);
            let mut diagnostic = BuildDiagnostic::new(code, message)
                .with_optional_location(Some(location_at(
                    owner,
                    path,
                    package_order,
                    &pointer,
                    lines,
                )));
            let field = relative.trim_start_matches('/');
            if !field.is_empty() {
                diagnostic = diagnostic.with_field(field);
            }
            if let Some(actual) = &actual {
                diagnostic = diagnostic.with_actual(actual);
            }
            match code {
                DiagnosticCode::UnknownFact => {
                    diagnostic = diagnostic
                        .with_expected("core:health 或 core:hunger")
                        .with_candidates(["core:health", "core:hunger"]);
                }
                DiagnosticCode::MissingBinding => {
                    let operation = value_at(value, &relative)
                        .and_then(|item| item.get("type"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or(actual);
                    let type_pointer = if operation.is_some() && !relative.ends_with("/type") {
                        format!("{relative}/type")
                    } else {
                        relative.clone()
                    };
                    let type_pointer = if relative.is_empty() {
                        base_pointer.to_string()
                    } else {
                        format!("{base_pointer}{type_pointer}")
                    };
                    diagnostic = diagnostic
                        .with_expected("已安装的操作或绑定")
                        .with_candidates(["core:damage", "core:request_death"])
                        .with_optional_location(Some(location_at(
                            owner,
                            path,
                            package_order,
                            &type_pointer,
                            lines,
                        )));
                    if let Some(operation) = operation {
                        diagnostic = diagnostic
                            .with_operation(operation)
                            .with_field("actions/type");
                    }
                }
                DiagnosticCode::BadPhase => {
                    diagnostic = diagnostic
                        .with_expected("pre_combat 或 reaction")
                        .with_candidates(["pre_combat", "reaction"]);
                    if let Some(phase) = actual {
                        diagnostic = diagnostic.with_phase(phase);
                    }
                }
                _ => {}
            }
            return Err(diagnostic);
        }
    };
    if let Err(error) = deserializer.end() {
        return Err(BuildDiagnostic::new(
            DiagnosticCode::InvalidRange,
            strip_json_location(&error.to_string()),
        )
        .with_optional_location(Some(location_at(
            owner,
            path,
            package_order,
            base_pointer,
            lines,
        ))));
    }
    Ok(typed)
}

fn rule_field_pointer(field: Option<&str>, base: &str) -> String {
    match field {
        None | Some("") | Some("core:death") => base.to_string(),
        Some("id") => format!("{base}/id"),
        Some("enabled") => format!("{base}/enabled"),
        Some("when.attribute") => format!("{base}/when/attribute"),
        Some("trigger.ticks") => format!("{base}/trigger/ticks"),
        Some("actions") => format!("{base}/actions"),
        Some(field) if field.starts_with("actions/") => {
            format!("{base}/actions/{}", &field["actions/".len()..])
        }
        Some(field) if field.starts_with("when.") => {
            format!("{base}/when/{}", &field["when.".len()..])
        }
        Some(field) if field.starts_with('/') => format!("{base}{field}"),
        Some(field) => child_pointer(base, field),
    }
}

struct JsonParser<'a> {
    source: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: u32,
    lines: BTreeMap<String, u32>,
}

struct ParseFailure {
    pointer: String,
    line: u32,
    message: String,
}

impl<'a> JsonParser<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            bytes: source.as_bytes(),
            pos: 0,
            line: 1,
            lines: BTreeMap::new(),
        }
    }

    fn error(&self, pointer: &str, message: impl Into<String>) -> ParseFailure {
        ParseFailure {
            pointer: pointer.to_string(),
            line: self.line,
            message: message.into(),
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&byte) = self.bytes.get(self.pos) {
            match byte {
                b' ' | b'\r' | b'\t' => self.pos += 1,
                b'\n' => {
                    self.pos += 1;
                    self.line += 1;
                }
                _ => break,
            }
        }
    }

    fn parse(mut self) -> Result<(Value, BTreeMap<String, u32>), ParseFailure> {
        self.skip_ws();
        let value = self.parse_value("")?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err(self.error("", "JSON 末尾存在多余内容"));
        }
        Ok((value, self.lines))
    }

    fn parse_value(&mut self, pointer: &str) -> Result<Value, ParseFailure> {
        self.skip_ws();
        self.lines.entry(pointer.to_string()).or_insert(self.line);
        let Some(&byte) = self.bytes.get(self.pos) else {
            return Err(self.error(pointer, "JSON 意外结束"));
        };
        match byte {
            b'{' => self.parse_object(pointer),
            b'[' => self.parse_array(pointer),
            b'"' => self.parse_string(pointer).map(Value::String),
            b't' => {
                self.expect_literal("true", pointer)?;
                Ok(Value::Bool(true))
            }
            b'f' => {
                self.expect_literal("false", pointer)?;
                Ok(Value::Bool(false))
            }
            b'n' => {
                self.expect_literal("null", pointer)?;
                Ok(Value::Null)
            }
            b'-' | b'0'..=b'9' => self.parse_number(pointer),
            _ => Err(self.error(pointer, format!("JSON 意外字符 {:?}", byte as char))),
        }
    }

    fn expect_literal(&mut self, literal: &str, pointer: &str) -> Result<(), ParseFailure> {
        if self.bytes[self.pos..].starts_with(literal.as_bytes()) {
            self.pos += literal.len();
            Ok(())
        } else {
            Err(self.error(pointer, format!("无效 JSON 字面量，期望 {literal}")))
        }
    }

    fn parse_string(&mut self, pointer: &str) -> Result<String, ParseFailure> {
        let start = self.pos;
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err(self.error(pointer, "期望字符串"));
        }
        self.pos += 1;
        loop {
            let Some(&byte) = self.bytes.get(self.pos) else {
                return Err(self.error(pointer, "字符串未闭合"));
            };
            match byte {
                b'"' => {
                    self.pos += 1;
                    break;
                }
                b'\\' => {
                    self.pos += 1;
                    if self.pos >= self.bytes.len() {
                        return Err(self.error(pointer, "转义序列不完整"));
                    }
                    self.pos += 1;
                }
                b'\n' | b'\r' => return Err(self.error(pointer, "字符串内出现未转义换行")),
                _ => self.pos += 1,
            }
        }
        let raw = &self.source[start..self.pos];
        serde_json::from_str::<String>(raw).map_err(|error| self.error(pointer, error.to_string()))
    }

    fn parse_number(&mut self, pointer: &str) -> Result<Value, ParseFailure> {
        let start = self.pos;
        while let Some(&byte) = self.bytes.get(self.pos) {
            if byte.is_ascii_digit() || matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let raw = &self.source[start..self.pos];
        serde_json::from_str::<Value>(raw).map_err(|error| self.error(pointer, error.to_string()))
    }

    fn parse_object(&mut self, pointer: &str) -> Result<Value, ParseFailure> {
        self.pos += 1;
        let mut map = serde_json::Map::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b'"') {
                return Err(self.error(pointer, "对象键必须是字符串"));
            }
            let key_line = self.line;
            let key = self.parse_string(pointer)?;
            let child = child_pointer(pointer, &key);
            if map.contains_key(&key) {
                return Err(ParseFailure {
                    pointer: child,
                    line: key_line,
                    message: format!("重复键 {key}"),
                });
            }
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err(self.error(&child, "期望 ':'"));
            }
            self.pos += 1;
            let value = self.parse_value(&child)?;
            map.insert(key, value);
            self.skip_ws();
            match self.bytes.get(self.pos).copied() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.bytes.get(self.pos) == Some(&b'}') {
                        return Err(self.error(pointer, "JSON 不允许尾随逗号"));
                    }
                }
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(self.error(pointer, "对象缺少 ',' 或 '}'")),
            }
        }
        Ok(Value::Object(map))
    }

    fn parse_array(&mut self, pointer: &str) -> Result<Value, ParseFailure> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return Ok(Value::Array(items));
        }
        loop {
            let child = child_pointer(pointer, &items.len().to_string());
            items.push(self.parse_value(&child)?);
            self.skip_ws();
            match self.bytes.get(self.pos).copied() {
                Some(b',') => {
                    self.pos += 1;
                    self.skip_ws();
                    if self.bytes.get(self.pos) == Some(&b']') {
                        return Err(self.error(pointer, "JSON 不允许尾随逗号"));
                    }
                }
                Some(b']') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(self.error(pointer, "数组缺少 ',' 或 ']'")),
            }
        }
        Ok(Value::Array(items))
    }
}

fn parse_rule(
    owner: &str,
    path: &str,
    package_order: u32,
    index: usize,
    value: &Value,
    lines: &BTreeMap<String, u32>,
    errors: &mut BuildErrors,
) -> Option<SourcedRule> {
    let base = format!("/definitions/{index}");
    let rule: Rule = match deserialize_at(owner, path, package_order, &base, value, lines) {
        Ok(rule) => rule,
        Err(diagnostic) => {
            errors.push(diagnostic);
            return None;
        }
    };
    let mut valid = true;
    if rule
        .id
        .split_once(':')
        .is_none_or(|(prefix, _)| prefix != owner)
    {
        valid = false;
        let location =
            location_at(owner, path, package_order, &format!("{base}/id"), lines);
        errors.push(
            BuildDiagnostic::new(
                DiagnosticCode::ReservedOp,
                format!("命名空间越权：{}", rule.id),
            )
            .with_rule(&rule.id)
            .with_location(location)
            .with_field("id")
            .with_expected(format!("{owner}:<rule>"))
            .with_actual(&rule.id)
            .with_context("namespace_owner", owner),
        );
    }
    // 覆盖不能掩盖无效声明；单条规则的校验错误全部收集。
    if let Err(error) = Program::compile(vec![rule.clone()]) {
        for mut diagnostic in error.into_errors().into_vec() {
            if diagnostic.rule.is_none() {
                diagnostic.rule = Some(rule.id.clone());
            }
            let pointer = rule_field_pointer(diagnostic.field.as_deref(), &base);
            let location = location_at(owner, path, package_order, &pointer, lines);
            diagnostic.location = Some(location);
            errors.push(diagnostic);
            valid = false;
        }
    }
    if !valid {
        return None;
    }
    let line = |field: &str| {
        field_location(owner, path, package_order, &base, field, lines)
    };
    let field_locations = BTreeMap::from([
        ("enabled", line("/enabled")),
        ("interval_ticks", line("/trigger/ticks")),
        ("damage_amount", line("/actions/0/amount")),
    ]);
    Some(SourcedRule {
        location: location_at(owner, path, package_order, &base, lines),
        rule,
        field_locations,
    })
}

fn parse_override(
    owner: &str,
    path: &str,
    package_order: u32,
    index: usize,
    value: &Value,
    lines: &BTreeMap<String, u32>,
    errors: &mut BuildErrors,
) -> Option<SourcedOverride> {
    let base = format!("/overrides/{index}");
    let patch: Override = match deserialize_at(owner, path, package_order, &base, value, lines) {
        Ok(patch) => patch,
        Err(diagnostic) => {
            errors.push(diagnostic);
            return None;
        }
    };
    let mut valid = true;
    for mut diagnostic in patch.set.diagnostics().into_vec() {
        let suffix = match diagnostic.field.as_deref() {
            Some("set") | None => "/set".to_string(),
            Some(field) => format!("/set/{field}"),
        };
        let pointer = format!("{base}{suffix}");
        let location = location_at(owner, path, package_order, &pointer, lines);
        diagnostic.final_origin = Some(location.display_path());
        diagnostic.location = Some(location);
        errors.push(diagnostic);
        valid = false;
    }
    if !valid {
        return None;
    }
    let line = |field: &str| {
        field_location(owner, path, package_order, &base, field, lines)
    };
    let field_locations = BTreeMap::from([
        ("enabled", line("/set/enabled")),
        ("interval_ticks", line("/set/interval_ticks")),
        ("damage_amount", line("/set/damage_amount")),
    ]);
    Some(SourcedOverride {
        location: location_at(owner, path, package_order, &base, lines),
        target_location: location_at(
            owner,
            path,
            package_order,
            &format!("{base}/target"),
            lines,
        ),
        set_location: location_at(owner, path, package_order, &format!("{base}/set"), lines),
        field_locations,
        patch,
    })
}

pub(super) fn parse_document(
    owner: &str,
    path: &str,
    text: &str,
    package_order: u32,
) -> Result<ParsedDocument, BuildErrors> {
    let clean;
    let json = if path.ends_with(".jsonc") {
        clean = crate::static_data::strip_jsonc(text);
        &clean
    } else {
        text
    };
    let (root, lines) = match JsonParser::new(json).parse() {
        Ok(parsed) => parsed,
        Err(failure) => {
            let mut location = DiagnosticLocation::new(owner, path, &failure.pointer)
                .with_package_order(package_order);
            if failure.line > 0 {
                location = location.with_line(failure.line);
            }
            return Err(BuildErrors::from_diagnostic(
                BuildDiagnostic::new(
                    DiagnosticCode::InvalidRange,
                    format!("JSON 解析失败：{}", failure.message),
                )
                .with_location(location),
            ));
        }
    };
    let Some(object) = root.as_object() else {
        return Err(BuildErrors::from_diagnostic(
            BuildDiagnostic::new(DiagnosticCode::InvalidRange, "规则文件必须是 JSON 对象")
                .with_location(location_at(
                    owner,
                    path,
                    package_order,
                    "",
                    &lines,
                )),
        ));
    };
    let mut errors = BuildErrors::new();
    for key in object.keys() {
        if !matches!(key.as_str(), "schema" | "definitions" | "overrides") {
            let pointer = child_pointer("", key);
            errors.push(
                BuildDiagnostic::new(
                    DiagnosticCode::InvalidRange,
                    format!("未知字段 `{key}`"),
                )
                .with_location(location_at(owner, path, package_order, &pointer, &lines))
                .with_field(key.clone()),
            );
        }
    }
    let mut schema = None;
    match object.get("schema") {
        Some(value) => match deserialize_at::<u32>(
            owner,
            path,
            package_order,
            "/schema",
            value,
            &lines,
        ) {
            Ok(value) => schema = Some(value),
            Err(diagnostic) => errors.push(diagnostic),
        },
        None => errors.push(
            BuildDiagnostic::new(DiagnosticCode::InvalidRange, "缺少字段 `schema`")
                .with_location(location_at(owner, path, package_order, "", &lines))
                .with_field("schema"),
        ),
    }
    if let Some(value) = schema {
        if value != 1 {
            errors.push(
                BuildDiagnostic::new(
                    DiagnosticCode::InvalidRange,
                    format!("不支持 schema {value}"),
                )
                .with_location(location_at(owner, path, package_order, "/schema", &lines))
                .with_field("schema")
                .with_expected("1")
                .with_actual(value.to_string()),
            );
        }
    }
    let mut document = ParsedDocument::default();
    match object.get("definitions") {
        Some(Value::Array(items)) => {
            for (index, value) in items.iter().enumerate() {
                if let Some(rule) = parse_rule(
                    owner,
                    path,
                    package_order,
                    index,
                    value,
                    &lines,
                    &mut errors,
                ) {
                    document.definitions.push(rule);
                }
            }
        }
        Some(_) => errors.push(
            BuildDiagnostic::new(
                DiagnosticCode::InvalidRange,
                "`definitions` 必须是数组",
            )
            .with_location(location_at(
                owner,
                path,
                package_order,
                "/definitions",
                &lines,
            ))
            .with_field("definitions"),
        ),
        None => errors.push(
            BuildDiagnostic::new(DiagnosticCode::InvalidRange, "缺少字段 `definitions`")
                .with_location(location_at(owner, path, package_order, "", &lines))
                .with_field("definitions"),
        ),
    }
    match object.get("overrides") {
        Some(Value::Array(items)) => {
            for (index, value) in items.iter().enumerate() {
                if let Some(patch) = parse_override(
                    owner,
                    path,
                    package_order,
                    index,
                    value,
                    &lines,
                    &mut errors,
                ) {
                    document.overrides.push(patch);
                }
            }
        }
        Some(_) => errors.push(
            BuildDiagnostic::new(DiagnosticCode::InvalidRange, "`overrides` 必须是数组")
                .with_location(location_at(
                    owner,
                    path,
                    package_order,
                    "/overrides",
                    &lines,
                ))
                .with_field("overrides"),
        ),
        None => errors.push(
            BuildDiagnostic::new(DiagnosticCode::InvalidRange, "缺少字段 `overrides`")
                .with_location(location_at(owner, path, package_order, "", &lines))
                .with_field("overrides"),
        ),
    }
    if errors.is_empty() {
        Ok(document)
    } else {
        Err(errors)
    }
}

pub(super) fn parse(owner: &str, path: &str, text: &str) -> Result<(), String> {
    parse_document(owner, path, text, 0)
        .map(drop)
        .map_err(|errors| errors.to_string())
}

#[allow(dead_code)]
fn _keep_imports_used(_: Action, _: Trigger) {}
