//! v3：定义身份与有界模块表。宿主负责模块 schema 与负载语义。
use super::{field_path, indexed_path, validate_ordered_string, Reader, Writer};
use crate::save::codec::{expect_max, expect_nonzero};
use crate::save::{
    FrozenSection, FrozenWorld, SaveError, SaveErrorKind, MAX_SECTION_COUNT, MAX_SECTION_ID_LEN,
    MAX_SECTION_PAYLOAD_LEN, MAX_TOTAL_SECTION_PAYLOAD_LEN,
};

const ROOT: &str = "world.meta";

fn count_limit(count: usize, offset: usize) -> Result<(), SaveError> {
    expect_nonzero(ROOT, "section_count", offset, "section_count", count as i64)?;
    expect_max(
        ROOT,
        "section_count",
        offset,
        "section_count",
        count as u64,
        MAX_SECTION_COUNT.into(),
    )
}

fn check_id(path: &str, id: &str, previous: Option<&str>, offset: usize) -> Result<(), SaveError> {
    validate_ordered_string(path, "id", id, previous, MAX_SECTION_ID_LEN, offset)?;
    if id.chars().any(char::is_control) {
        return Err(SaveError::new(
            field_path(path, "id"),
            offset,
            SaveErrorKind::InvalidString { what: "section id" },
        ));
    }
    Ok(())
}

fn account(path: &str, offset: usize, len: u64, total: &mut u64) -> Result<(), SaveError> {
    expect_max(
        path,
        "payload_len",
        offset,
        "section payload",
        len,
        MAX_SECTION_PAYLOAD_LEN.into(),
    )?;
    // 单段已限长，最多 64 段，u64 累加不会溢出。
    *total += len;
    expect_max(
        path,
        "payload_len",
        offset,
        "total section payload",
        *total,
        MAX_TOTAL_SECTION_PAYLOAD_LEN.into(),
    )
}

pub(super) fn encode(writer: &mut Writer, data: &FrozenWorld) -> Result<(), SaveError> {
    expect_nonzero(
        ROOT,
        "definition_version",
        writer.len(),
        "definition_version",
        data.definition_version.into(),
    )?;
    writer.u16(data.definition_version);
    writer.bytes(&data.definition_fingerprint);
    count_limit(data.sections.len(), writer.len())?;
    writer.u16(u16::try_from(data.sections.len()).expect("段数已校验"));
    let mut total = 0;
    let mut previous = None;
    for (index, section) in data.sections.iter().enumerate() {
        let path = indexed_path(ROOT, "sections", index);
        check_id(&path, &section.id, previous, writer.len())?;
        previous = Some(section.id.as_str());
        writer.u16(u16::try_from(section.id.len()).expect("名称长度已校验"));
        writer.bytes(section.id.as_bytes());
        expect_nonzero(
            &path,
            "schema",
            writer.len(),
            "schema",
            section.schema.into(),
        )?;
        writer.u16(section.schema);
        account(
            &path,
            writer.len(),
            section.payload.len() as u64,
            &mut total,
        )?;
        writer.u32(u32::try_from(section.payload.len()).expect("负载长度已校验"));
        writer.bytes(&section.payload);
    }
    Ok(())
}

pub(super) fn decode(reader: &mut Reader<'_>) -> Result<FrozenWorld, SaveError> {
    let offset = reader.offset();
    let definition_version = reader.u16("world.meta.definition_version")?;
    expect_nonzero(
        ROOT,
        "definition_version",
        offset,
        "definition_version",
        definition_version.into(),
    )?;
    let mut definition_fingerprint = [0; 32];
    definition_fingerprint.copy_from_slice(reader.take(32, "world.meta.definition_fingerprint")?);
    let offset = reader.offset();
    let count = usize::from(reader.u16("world.meta.section_count")?);
    count_limit(count, offset)?;
    let mut sections = Vec::with_capacity(count);
    let mut total = 0;
    let mut previous = None;
    for index in 0..count {
        let path = indexed_path(ROOT, "sections", index);
        let offset = reader.offset();
        let len = reader.u16(&field_path(&path, "id_len"))?;
        expect_max(
            &path,
            "id_len",
            offset,
            "section id length",
            len.into(),
            MAX_SECTION_ID_LEN.into(),
        )?;
        let id_path = field_path(&path, "id");
        let id = std::str::from_utf8(reader.take(usize::from(len), &id_path)?).map_err(|_| {
            SaveError::new(
                id_path,
                offset + 2,
                SaveErrorKind::InvalidString { what: "section id" },
            )
        })?;
        check_id(&path, id, previous, offset)?;
        previous = Some(id);
        let offset = reader.offset();
        let schema = reader.u16(&field_path(&path, "schema"))?;
        expect_nonzero(&path, "schema", offset, "schema", schema.into())?;
        let offset = reader.offset();
        let len = reader.u32(&field_path(&path, "payload_len"))?;
        account(&path, offset, len.into(), &mut total)?;
        let payload = reader
            .take(super::u32_len(len), &field_path(&path, "payload"))?
            .to_vec();
        sections.push(FrozenSection {
            id: id.into(),
            schema,
            payload,
        });
    }
    Ok(FrozenWorld {
        definition_version,
        definition_fingerprint,
        sections,
    })
}
