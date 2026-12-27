//! v3 定义段。动态状态和 Actor 数据不属于这些段，调用方须另行检查。
use super::{validate_saved, DiagnosticLocation, PreparedRules, Program, RuleOrigin, MAX_RULES};
use game_engine::save::FrozenSection;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// 规则诊断来源旁表。缺失此段代表旧 v3 存档，仍可正常恢复。
pub const DIAGNOSTICS_SECTION_ID: &str = "core:diagnostics";
pub const DIAGNOSTICS_SECTION_SCHEMA: u16 = 1;
const DIAGNOSTICS_ENCODING_VERSION: u16 = 1;
const MAX_DIAGNOSTIC_ENTRIES: usize = MAX_RULES * 4;
const MAX_DIAGNOSTICS_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
const MAX_RULE_ID_BYTES: usize = 64 + 1 + 64;
const MAX_DIAGNOSTIC_KEY_BYTES: usize = MAX_RULE_ID_BYTES + 32;
const MAX_PACKAGE_BYTES: usize = 64;
const MAX_PATH_BYTES: usize = 512;
const MAX_POINTER_BYTES: usize = 512;
const MAX_ORIGIN_BYTES: usize = 1024;
const FIELD_KEY_SEPARATOR: &str = "#field:";
const DIAGNOSTIC_FIELDS: [&str; 3] = ["enabled", "interval_ticks", "damage_amount"];

pub(super) fn field_key(rule_id: &str, field: &str) -> String {
    format!("{rule_id}{FIELD_KEY_SEPARATOR}{field}")
}

#[derive(Default)]
struct DiagnosticsV1 {
    origins: BTreeMap<String, RuleOrigin>,
    locations: BTreeMap<String, DiagnosticLocation>,
}

impl DiagnosticsV1 {
    fn keys(&self) -> BTreeSet<&str> {
        self.origins
            .keys()
            .chain(self.locations.keys())
            .map(String::as_str)
            .collect()
    }

    fn validate_against(&self, program: &Program) -> Result<(), String> {
        for key in self.keys() {
            validate_key(key)?;
            let (rule, field) = match key.split_once(FIELD_KEY_SEPARATOR) {
                Some((rule, field)) => (rule, Some(field)),
                None => (key, None),
            };
            let Some(index) = program.rule_id(rule) else {
                return Err(format!("unknown rule in core:diagnostics: {rule}"));
            };
            if let Some(field) = field {
                let rule = &program.rules()[index];
                let applies = match field {
                    "enabled" => true,
                    "interval_ticks" => matches!(rule.trigger, super::Trigger::Interval { .. }),
                    "damage_amount" => {
                        matches!(rule.actions.as_slice(), [super::Action::Damage { .. }])
                    }
                    _ => false,
                };
                if !applies {
                    return Err(format!(
                        "invalid field source {rule_id}.{field}",
                        rule_id = rule.id
                    ));
                }
            }
        }
        Ok(())
    }

    fn encode(&self) -> Result<Vec<u8>, String> {
        let keys = self.keys();
        if keys.len() > MAX_DIAGNOSTIC_ENTRIES {
            return Err("core:diagnostics exceeds entry limit".into());
        }
        let mut out = Vec::new();
        out.extend(DIAGNOSTICS_ENCODING_VERSION.to_le_bytes());
        out.extend((keys.len() as u16).to_le_bytes());
        for key in keys {
            put_string(&mut out, key, MAX_DIAGNOSTIC_KEY_BYTES, "rule key", false)?;
            match self.origins.get(key) {
                Some(origin) => {
                    out.push(1);
                    put_string(
                        &mut out,
                        &origin.package,
                        MAX_PACKAGE_BYTES,
                        "origin package",
                        true,
                    )?;
                    put_string(&mut out, &origin.file, MAX_PATH_BYTES, "origin file", false)?;
                    put_string(
                        &mut out,
                        &origin.location,
                        MAX_ORIGIN_BYTES,
                        "origin location",
                        true,
                    )?;
                }
                None => out.push(0),
            }
            match self.locations.get(key) {
                Some(location) => {
                    out.push(1);
                    put_string(
                        &mut out,
                        &location.package,
                        MAX_PACKAGE_BYTES,
                        "location package",
                        true,
                    )?;
                    put_string(
                        &mut out,
                        &location.file,
                        MAX_PATH_BYTES,
                        "location file",
                        false,
                    )?;
                    put_string(
                        &mut out,
                        &location.pointer,
                        MAX_POINTER_BYTES,
                        "location pointer",
                        true,
                    )?;
                    match location.line {
                        Some(line) => {
                            if line == 0 {
                                return Err("invalid diagnostic source line".into());
                            }
                            out.push(1);
                            out.extend(line.to_le_bytes());
                        }
                        None => out.push(0),
                    }
                    out.extend(location.package_order.to_le_bytes());
                }
                None => out.push(0),
            }
            if out.len() > MAX_DIAGNOSTICS_PAYLOAD_BYTES {
                return Err("core:diagnostics exceeds size limit".into());
            }
        }
        Ok(out)
    }

    fn decode(mut bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_DIAGNOSTICS_PAYLOAD_BYTES {
            return Err("core:diagnostics exceeds size limit".into());
        }
        if take_u16(&mut bytes)? != DIAGNOSTICS_ENCODING_VERSION {
            return Err("unsupported core:diagnostics encoding version".into());
        }
        let count = usize::from(take_u16(&mut bytes)?);
        if count > MAX_DIAGNOSTIC_ENTRIES {
            return Err("invalid core:diagnostics entry count".into());
        }
        let mut origins = BTreeMap::new();
        let mut locations = BTreeMap::new();
        let mut previous: Option<String> = None;
        for _ in 0..count {
            let key = take_string(&mut bytes, MAX_DIAGNOSTIC_KEY_BYTES, "rule key", false)?;
            validate_key(&key)?;
            if previous.as_deref().is_some_and(|prev| prev >= key.as_str()) {
                return Err("core:diagnostics entries must be sorted by unique key".into());
            }
            previous = Some(key.clone());
            let origin = match take_u8(&mut bytes)? {
                0 => None,
                1 => Some(RuleOrigin {
                    package: take_string(&mut bytes, MAX_PACKAGE_BYTES, "origin package", true)?,
                    file: take_string(&mut bytes, MAX_PATH_BYTES, "origin file", false)?,
                    location: take_string(&mut bytes, MAX_ORIGIN_BYTES, "origin location", true)?,
                }),
                _ => return Err("invalid origin tag in core:diagnostics".into()),
            };
            let location = match take_u8(&mut bytes)? {
                0 => None,
                1 => {
                    let package =
                        take_string(&mut bytes, MAX_PACKAGE_BYTES, "location package", true)?;
                    let file = take_string(&mut bytes, MAX_PATH_BYTES, "location file", false)?;
                    let pointer =
                        take_string(&mut bytes, MAX_POINTER_BYTES, "location pointer", true)?;
                    let line = match take_u8(&mut bytes)? {
                        0 => None,
                        1 => {
                            let line = u32::from_le_bytes(take_array(&mut bytes)?);
                            if line == 0 {
                                return Err("invalid diagnostic source line".into());
                            }
                            Some(line)
                        }
                        _ => return Err("invalid line tag in core:diagnostics".into()),
                    };
                    let package_order = u32::from_le_bytes(take_array(&mut bytes)?);
                    Some(DiagnosticLocation {
                        package,
                        file,
                        pointer,
                        line,
                        package_order,
                    })
                }
                _ => return Err("invalid location tag in core:diagnostics".into()),
            };
            if let Some(origin) = origin {
                origins.insert(key.clone(), origin);
            }
            if let Some(location) = location {
                locations.insert(key, location);
            }
        }
        if !bytes.is_empty() {
            return Err("trailing core:diagnostics bytes".into());
        }
        Ok(Self { origins, locations })
    }
}

fn take<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8], String> {
    let (head, rest) = input
        .split_at_checked(len)
        .ok_or_else(|| "truncated core:diagnostics".to_string())?;
    *input = rest;
    Ok(head)
}

fn take_u8(input: &mut &[u8]) -> Result<u8, String> {
    Ok(take(input, 1)?[0])
}

fn take_u16(input: &mut &[u8]) -> Result<u16, String> {
    Ok(u16::from_le_bytes(take_array(input)?))
}

fn take_array<const N: usize>(input: &mut &[u8]) -> Result<[u8; N], String> {
    let bytes = take(input, N)?;
    let mut out = [0u8; N];
    out.copy_from_slice(bytes);
    Ok(out)
}

fn validate_text(value: &str, max: usize, what: &str, allow_empty: bool) -> Result<(), String> {
    if (!allow_empty && value.is_empty())
        || value.len() > max
        || value.chars().any(char::is_control)
    {
        return Err(format!("invalid {what} in core:diagnostics"));
    }
    Ok(())
}

fn validate_package(value: &str, what: &str, allow_empty: bool) -> Result<(), String> {
    validate_text(value, MAX_PACKAGE_BYTES, what, allow_empty)?;
    if value.contains(['/', '\\']) {
        return Err(format!("invalid {what} in core:diagnostics"));
    }
    Ok(())
}

fn validate_relative_path(value: &str, what: &str) -> Result<(), String> {
    validate_text(value, MAX_PATH_BYTES, what, false)?;
    let bytes = value.as_bytes();
    if value.starts_with(['/', '\\']) || (bytes.len() >= 2 && bytes[1] == b':') {
        return Err(format!("{what} must be a relative package path"));
    }
    if value
        .split(['/', '\\'])
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(format!("{what} must be a relative package path"));
    }
    Ok(())
}

fn validate_pointer(value: &str, what: &str) -> Result<(), String> {
    validate_text(value, MAX_POINTER_BYTES, what, true)?;
    if value.is_empty() {
        return Ok(());
    }
    if !value.starts_with('/') || value == "/" {
        return Err(format!("invalid {what} in core:diagnostics"));
    }
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '~' && !matches!(chars.next(), Some('0' | '1')) {
            return Err(format!("invalid {what} in core:diagnostics"));
        }
    }
    Ok(())
}

fn validate_origin_text(value: &str) -> Result<(), String> {
    validate_text(value, MAX_ORIGIN_BYTES, "origin location", true)
}

fn validate_key(key: &str) -> Result<(), String> {
    validate_text(key, MAX_DIAGNOSTIC_KEY_BYTES, "rule key", false)?;
    if let Some((rule, field)) = key.split_once(FIELD_KEY_SEPARATOR) {
        validate_text(rule, MAX_RULE_ID_BYTES, "rule id", false)?;
        if !DIAGNOSTIC_FIELDS.contains(&field) {
            return Err("invalid diagnostic field in core:diagnostics".into());
        }
    } else {
        validate_text(key, MAX_RULE_ID_BYTES, "rule id", false)?;
    }
    Ok(())
}

fn validate_origin(origin: &RuleOrigin) -> Result<(), String> {
    validate_package(&origin.package, "origin package", true)?;
    validate_relative_path(&origin.file, "origin file")?;
    validate_origin_text(&origin.location)
}

fn validate_location(location: &DiagnosticLocation) -> Result<(), String> {
    validate_package(&location.package, "location package", true)?;
    validate_relative_path(&location.file, "location file")?;
    validate_pointer(&location.pointer, "location pointer")?;
    if location.line == Some(0) {
        return Err("invalid diagnostic source line".into());
    }
    Ok(())
}

fn put_string(
    out: &mut Vec<u8>,
    value: &str,
    max: usize,
    what: &str,
    allow_empty: bool,
) -> Result<(), String> {
    if what.contains("package") {
        validate_package(value, what, allow_empty)?;
    } else if what.contains("file") {
        validate_relative_path(value, what)?;
    } else if what.contains("pointer") {
        validate_pointer(value, what)?;
    } else if what.contains("location") {
        validate_text(value, max, what, allow_empty)?;
    } else {
        validate_text(value, max, what, allow_empty)?;
    }
    let len = u16::try_from(value.len()).map_err(|_| format!("invalid {what} length"))?;
    out.extend(len.to_le_bytes());
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

fn take_string(
    input: &mut &[u8],
    max: usize,
    what: &str,
    allow_empty: bool,
) -> Result<String, String> {
    let len = usize::from(take_u16(input)?);
    if len > max {
        return Err(format!("invalid {what} length in core:diagnostics"));
    }
    let value = std::str::from_utf8(take(input, len)?)
        .map_err(|_| format!("invalid {what} in core:diagnostics"))?
        .to_owned();
    if what.contains("package") {
        validate_package(&value, what, allow_empty)?;
    } else if what.contains("file") {
        validate_relative_path(&value, what)?;
    } else if what.contains("pointer") {
        validate_pointer(&value, what)?;
    } else if what.contains("location") {
        validate_origin_text(&value)?;
    } else {
        validate_text(&value, max, what, allow_empty)?;
    }
    Ok(value)
}

fn encode_diagnostics(
    origins: &BTreeMap<String, RuleOrigin>,
    locations: &BTreeMap<String, DiagnosticLocation>,
) -> Result<Vec<u8>, String> {
    let diagnostics = DiagnosticsV1 {
        origins: origins.clone(),
        locations: locations.clone(),
    };
    for origin in diagnostics.origins.values() {
        validate_origin(origin)?;
    }
    for location in diagnostics.locations.values() {
        validate_location(location)?;
    }
    diagnostics.encode()
}

fn decode_diagnostics(bytes: &[u8]) -> Result<DiagnosticsV1, String> {
    DiagnosticsV1::decode(bytes)
}

pub(crate) fn validate_diagnostics_section(payload: &[u8]) -> Result<(), String> {
    decode_diagnostics(payload).map(drop)
}

impl PreparedRules {
    /// 提取建档表单能够表达的最终值。无法表达的形状必须显式拒绝。
    pub(crate) fn creation_options(&self) -> Result<super::source::Options, String> {
        let rule = self
            .program
            .rules()
            .iter()
            .find(|r| r.id == "core:starvation")
            .ok_or("缺少 core:starvation")?;
        let (super::Trigger::Interval { ticks }, [super::Action::Damage { amount }]) =
            (rule.trigger, rule.actions.as_slice())
        else {
            return Err("当前建档表单无法表达原档的饥饿规则".into());
        };
        Ok(super::source::Options {
            survival: Some(rule.enabled),
            interval_ticks: Some(ticks),
            damage_amount: Some(*amount),
        })
    }

    /// 输出规则子系统的两个只读段，完整世界还需要配置和运行状态。
    pub fn frozen_sections(&self) -> [FrozenSection; 2] {
        [
            FrozenSection {
                id: "core:program".into(),
                schema: 1,
                payload: self.program.canonical_bytes(),
            },
            FrozenSection {
                id: "core:schedule".into(),
                schema: 1,
                payload: self.plan.canonical_bytes(),
            },
        ]
    }

    /// 诊断来源旁表，只含包内相对路径与字段出处；不参与任何模拟身份计算。
    pub fn frozen_diagnostics_section(&self) -> Result<FrozenSection, String> {
        let diagnostics = DiagnosticsV1 {
            origins: (*self.origins).clone(),
            locations: (*self.rule_locations).clone(),
        };
        diagnostics.validate_against(&self.program)?;
        let payload = encode_diagnostics(&diagnostics.origins, &diagnostics.locations)?;
        Ok(FrozenSection {
            id: DIAGNOSTICS_SECTION_ID.into(),
            schema: DIAGNOSTICS_SECTION_SCHEMA,
            payload,
        })
    }

    /// 规则字段的最终来源；旧档或直接构造的程序可能为空。
    pub fn field_origin(&self, rule_id: &str, field: &str) -> Option<&RuleOrigin> {
        self.origins.get(&field_key(rule_id, field))
    }

    /// 规则字段的结构化源位置；旧档或直接构造的程序可能为空。
    pub fn field_location(&self, rule_id: &str, field: &str) -> Option<&DiagnosticLocation> {
        self.rule_locations.get(&field_key(rule_id, field))
    }

    /// 仅校验冻结字节；不会打开内容目录，也不会调用新世界分组器。
    pub fn from_sections(
        sections: &[FrozenSection],
        survival: bool,
        expected_rules: [u8; 32],
    ) -> Result<Self, String> {
        let payload = |name: &str, required: bool| -> Result<Option<&[u8]>, String> {
            let mut matching = sections.iter().filter(|s| s.id == name);
            let section = matching.next();
            if matching.next().is_some() {
                return Err(format!("duplicate section {name}"));
            }
            let Some(section) = section else {
                return if required {
                    Err(format!("missing {name}"))
                } else {
                    Ok(None)
                };
            };
            if section.schema != 1 {
                return Err(format!("invalid section {name}"));
            }
            Ok(Some(section.payload.as_slice()))
        };
        let program = Program::from_canonical_bytes(
            payload("core:program", true)?.ok_or("missing core:program")?,
        )
        .map_err(|e| e.to_string())?;
        if program.rule_id("core:death").is_none() {
            return Err("missing core:death".into());
        }
        let plan = validate_saved(
            payload("core:schedule", true)?.ok_or("missing core:schedule")?,
            &program,
        )
        .map_err(|e| e.to_string())?;
        let (origins, rule_locations) = match payload(DIAGNOSTICS_SECTION_ID, false)? {
            Some(bytes) => {
                let diagnostics = decode_diagnostics(bytes)?;
                diagnostics.validate_against(&program)?;
                (diagnostics.origins, diagnostics.locations)
            }
            None => (BTreeMap::new(), BTreeMap::new()),
        };
        let prepared = Self {
            program: Arc::new(program),
            plan: Arc::new(plan),
            survival,
            origins: Arc::new(origins),
            rule_locations: Arc::new(rule_locations),
        };
        if prepared.fingerprint() != expected_rules {
            return Err("R010_PLAN_MISMATCH rule fingerprint".into());
        }
        Ok(prepared)
    }
}

#[test]
fn reopen_preserves_bytes_and_checks_both_sections() {
    let built = PreparedRules::builtin(true).unwrap();
    let sections = built.frozen_sections();
    let open =
        |data: &[FrozenSection]| PreparedRules::from_sections(data, true, built.fingerprint());
    assert_eq!(open(&sections).unwrap().frozen_sections(), sections);
    assert!(open(&sections[..1]).is_err());
    assert!(PreparedRules::from_sections(&sections, false, built.fingerprint()).is_err());
    for i in 0..2 {
        let mut bad = sections.clone();
        bad[i].payload.pop();
        assert!(open(&bad).is_err());
    }
}

#[test]
fn diagnostics_roundtrip_preserves_rule_field_and_override_sources() {
    let options = super::source::Options {
        survival: Some(true),
        interval_ticks: Some(30),
        damage_amount: Some(2),
    };
    let built = super::source::with_options(&[], options)
        .unwrap()
        .into_prepared();
    let origin = built.origin("core:starvation").unwrap().clone();
    assert_eq!(origin.package, "core");
    assert_eq!(origin.file, "rules/starvation.jsonc");
    let location = built.location("core:starvation").unwrap().clone();
    assert_eq!(location.package, "core");
    assert_eq!(location.file, "rules/starvation.jsonc");
    assert!(location.pointer.starts_with("/definitions/"));
    assert!(location.line.is_some());
    let field_origin = built
        .field_origin("core:starvation", "interval_ticks")
        .unwrap()
        .clone();
    assert_eq!(field_origin.location, "建档配置");
    let field_location = built
        .field_location("core:starvation", "interval_ticks")
        .unwrap()
        .clone();
    assert_eq!(field_location.package, "");
    assert_eq!(field_location.file, "建档配置");
    assert_eq!(field_location.pointer, "/set/interval_ticks");

    let mut sections = built.frozen_sections().to_vec();
    let diagnostics = built.frozen_diagnostics_section().unwrap();
    assert_eq!(diagnostics.id, DIAGNOSTICS_SECTION_ID);
    assert_eq!(diagnostics.schema, DIAGNOSTICS_SECTION_SCHEMA);
    let payload = diagnostics.payload.clone();
    sections.push(diagnostics);

    let reopened = PreparedRules::from_sections(&sections, true, built.fingerprint()).unwrap();
    assert_eq!(reopened.origin("core:starvation"), Some(&origin));
    assert_eq!(reopened.location("core:starvation"), Some(&location));
    assert_eq!(
        reopened.field_origin("core:starvation", "interval_ticks"),
        Some(&field_origin)
    );
    assert_eq!(
        reopened.field_location("core:starvation", "interval_ticks"),
        Some(&field_location)
    );
    assert_eq!(
        reopened.frozen_diagnostics_section().unwrap().payload,
        payload
    );
    assert_eq!(reopened.fingerprint(), built.fingerprint());

    let legacy = PreparedRules::from_sections(&sections[..2], true, built.fingerprint()).unwrap();
    assert!(legacy.origin("core:starvation").is_none());
    assert!(legacy.location("core:starvation").is_none());
    assert!(legacy
        .field_origin("core:starvation", "interval_ticks")
        .is_none());
    assert_eq!(legacy.fingerprint(), built.fingerprint());
    assert_eq!(legacy.frozen_sections(), built.frozen_sections());
}

fn source_package(path: &str, text: &str) -> crate::package::LoadedPackage {
    use crate::package::{LoadedPackage, PackageData, PackageManifest};
    let id = "extra";
    LoadedPackage {
        source: id.into(),
        manifest: PackageManifest {
            id: id.into(),
            version: 1,
            engine_api: 2,
            load_after: vec![],
            load_after_optional: vec![],
            conflicts: vec![],
            exclusive_groups: vec![],
            actions: vec![],
            input_bindings: vec![],
            params: vec![],
            presentation: vec![],
            data: vec![],
            rules: vec![path.to_owned()],
            scripts: vec![],
        },
        data: vec![],
        rules: vec![PackageData {
            path: path.to_owned(),
            text: text.to_owned(),
        }],
        scripts: vec![],
    }
}

#[test]
fn diagnostics_do_not_change_simulation_identity() {
    let text = r#"{
      "schema": 1,
      "definitions": [{
        "id": "extra:burn",
        "enabled": true,
        "phase": "pre_combat",
        "priority": 0,
        "when": { "attribute": "core:hunger", "lte": 0 },
        "trigger": { "type": "interval", "ticks": 60 },
        "actions": [{ "type": "core:damage", "amount": 1 }]
      }],
      "overrides": []
    }"#;
    let make = |path: &str| {
        super::source::with_options(
            &[source_package(path, text)],
            super::source::Options::survival(true),
        )
        .unwrap()
        .into_prepared()
    };
    let first = make("rules/first.jsonc");
    let second = make("rules/second.jsonc");
    assert_eq!(first.fingerprint(), second.fingerprint());
    assert_eq!(first.frozen_sections(), second.frozen_sections());
    let left = first.frozen_diagnostics_section().unwrap();
    let right = second.frozen_diagnostics_section().unwrap();
    assert_ne!(left.payload, right.payload);
    assert_eq!(
        first.origin("extra:burn").unwrap().file,
        "rules/first.jsonc"
    );
    assert_eq!(
        second.origin("extra:burn").unwrap().file,
        "rules/second.jsonc"
    );
}

#[test]
fn diagnostics_reject_truncated_trailing_oversized_and_malformed_sections() {
    let built = PreparedRules::builtin(true).unwrap();
    let mut sections = built.frozen_sections().to_vec();
    sections.push(built.frozen_diagnostics_section().unwrap());
    let open =
        |data: &[FrozenSection]| PreparedRules::from_sections(data, true, built.fingerprint());
    let mutate = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut bad = sections.clone();
        change(&mut bad[2].payload);
        assert!(open(&bad).is_err());
    };
    mutate(&|payload| {
        payload.pop();
    });
    mutate(&|payload| {
        payload.push(0);
    });
    mutate(&|payload| {
        payload[4..6].copy_from_slice(&u16::MAX.to_le_bytes());
    });
    mutate(&|payload| {
        payload[0..2].copy_from_slice(&2u16.to_le_bytes());
    });
    let mut oversized = sections.clone();
    oversized[2].payload = vec![0; MAX_DIAGNOSTICS_PAYLOAD_BYTES + 1];
    assert!(open(&oversized).is_err());
    let mut wrong_schema = sections.clone();
    wrong_schema[2].schema = 2;
    assert!(open(&wrong_schema).is_err());
    let mut duplicate = sections.clone();
    duplicate.push(sections[2].clone());
    assert!(open(&duplicate).is_err());
}
