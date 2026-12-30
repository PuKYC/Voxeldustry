#!/usr/bin/env python3
"""Summarize real Criterion `new/{benchmark,estimates,sample}.json` artifacts.

Only the Python standard library is used. The tool never runs benchmarks and never
approves optimizations: it reports raw reference measurements, missing data, and
explicit reasons why no optimization is released automatically.
"""

from __future__ import annotations

import argparse
import json
import math
import shutil
import sys
import tempfile
from pathlib import Path

SCHEMA_VERSION = 1

RULE_SIZES = (1000, 10000, 100000)
RULE_CASES = ("low_1pct", "full_100pct")
RULE_FUNCTIONS = (
    "runtime_generic",
    "runtime_precompiled",
    "runtime_jit",
    "handwritten_native",
)

VARIANT_SIZES = (1000, 10000)
VARIANT_FUNCTIONS = (
    "field_id_order_independent",
    "field_id_order_fused",
    "aligned_compact_independent",
    "aligned_compact_fused",
)

SNAPSHOT_SIZES = (1, 64, 512, 4096)
SNAPSHOT_FUNCTIONS = (
    "capture",
    "capture_entities",
    "capture_entities_archetype_cached",
    "encode",
)

OBSERVER_COUNTS = (1, 8, 32)
OBSERVER_SCENARIOS = ("sparse", "full", "transfer")
OBSERVER_FUNCTION = "publish_frame"
OBSERVER_ENTITIES = 128

JIT_ACCEPTANCE_MAX_RATIO = 1.2

CATEGORY_TITLES = (
    ("rule_settlement", "规则结算（手写 / 通用 / 预编译 / JIT）"),
    ("layout_fusion", "布局 × 融合"),
    ("snapshot", "逻辑快照采集与编码"),
    ("observer_projection", "观察者投影与表现采样"),
)


def build_expected():
    """Return the real benchmark ids emitted by game-engine/benches/simulation."""
    entries = []

    def add(category, group_id, function_id, role, **extra):
        full_id = f"{group_id}/{function_id}"
        entry = {
            "order": len(entries),
            "category": category,
            "group_id": group_id,
            "function_id": function_id,
            "full_id": full_id,
            "path_role": role,
        }
        entry.update(extra)
        entries.append(entry)
        return full_id

    for n in RULE_SIZES:
        for case in RULE_CASES:
            group = f"rule_settlement/n{n}/{case}"
            reference = f"{group}/runtime_generic"
            roles = {
                "runtime_generic": "通用运行时参考",
                "runtime_precompiled": "特化预编译候选",
                "runtime_jit": "JIT 自动策略候选",
                "handwritten_native": "独立手写对照",
            }
            for function_id in RULE_FUNCTIONS:
                add(
                    "rule_settlement",
                    group,
                    function_id,
                    roles[function_id],
                    entities=n,
                    window_ticks=5,
                    scenario=case,
                    reference_full_id=reference,
                    reference_kind="optimization_reference",
                    is_reference=function_id == "runtime_generic",
                )

    variant_roles = {
        "field_id_order_independent": "布局 FieldIdOrder · 融合关闭（参考）",
        "field_id_order_fused": "布局 FieldIdOrder · 融合开启",
        "aligned_compact_independent": "布局 AlignedCompact · 融合关闭",
        "aligned_compact_fused": "布局 AlignedCompact · 融合开启",
    }
    for n in VARIANT_SIZES:
        group = f"variants/n{n}"
        reference = f"{group}/field_id_order_independent"
        for function_id in VARIANT_FUNCTIONS:
            layout = (
                "FieldIdOrder"
                if function_id.startswith("field_id_order")
                else "AlignedCompact"
            )
            fusion = "fused" if function_id.endswith("_fused") else "independent"
            add(
                "layout_fusion",
                group,
                function_id,
                variant_roles[function_id],
                entities=n,
                window_ticks=5,
                layout=layout,
                fusion=fusion,
                reference_full_id=reference,
                reference_kind="optimization_reference",
                is_reference=function_id == "field_id_order_independent",
            )

    snapshot_roles = {
        "capture": "完整快照采集 capture",
        "capture_entities": "实体采集 capture_entities（参考）",
        "capture_entities_archetype_cached": "Archetype 缓存实体采集候选",
        "encode": "快照有界编码 encode",
    }
    for n in SNAPSHOT_SIZES:
        group = f"snapshot/n{n}"
        entity_reference = f"{group}/capture_entities"
        for function_id in SNAPSHOT_FUNCTIONS:
            if function_id == "capture_entities":
                reference = entity_reference
                reference_kind = "optimization_reference"
                is_reference = True
            elif function_id == "capture_entities_archetype_cached":
                reference = entity_reference
                reference_kind = "optimization_reference"
                is_reference = False
            else:
                reference = None
                reference_kind = None
                is_reference = False
            add(
                "snapshot",
                group,
                function_id,
                snapshot_roles[function_id],
                entities=n,
                window_ticks=None,
                reference_full_id=reference,
                reference_kind=reference_kind,
                is_reference=is_reference,
            )

    for observer_count in OBSERVER_COUNTS:
        for scenario in OBSERVER_SCENARIOS:
            group = f"observer_projection/observers{observer_count}/{scenario}"
            reference = f"observer_projection/observers1/{scenario}/{OBSERVER_FUNCTION}"
            add(
                "observer_projection",
                group,
                OBSERVER_FUNCTION,
                "逐观察者连接投影 / 编码 / 采样周期",
                entities=OBSERVER_ENTITIES,
                window_ticks=None,
                observer_count=observer_count,
                scenario=scenario,
                reference_full_id=reference,
                reference_kind="scaling_reference",
                is_reference=observer_count == 1,
            )

    return entries


def _is_number(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def _is_finite(value):
    return _is_number(value) and math.isfinite(float(value))


def _is_finite_positive(value):
    return _is_finite(value) and float(value) > 0.0


def _read_json(path):
    try:
        return json.loads(path.read_text(encoding="utf-8")), None
    except (OSError, UnicodeError, json.JSONDecodeError) as exc:
        return None, str(exc)


def _percentile(sorted_values, fraction):
    if not sorted_values:
        raise ValueError("cannot compute percentile of empty sample")
    if len(sorted_values) == 1:
        return float(sorted_values[0])
    position = (len(sorted_values) - 1) * fraction
    lower = math.floor(position)
    upper = math.ceil(position)
    weight = position - lower
    return float(
        sorted_values[lower] * (1.0 - weight) + sorted_values[upper] * weight
    )


def _extract_metrics(estimates, sample):
    if not isinstance(estimates, dict):
        raise ValueError("estimates.json 顶层不是对象")
    median_estimate = estimates.get("median")
    if not isinstance(median_estimate, dict):
        raise ValueError("estimates.json 缺少 median 对象")
    median = median_estimate.get("point_estimate")
    if not _is_finite_positive(median):
        raise ValueError("estimates.json median.point_estimate 必须为正有限数")
    median = float(median)

    ci_lower = None
    ci_upper = None
    confidence_interval = median_estimate.get("confidence_interval")
    if isinstance(confidence_interval, dict):
        lower = confidence_interval.get("lower_bound")
        upper = confidence_interval.get("upper_bound")
        if _is_finite(lower) and _is_finite(upper):
            ci_lower = float(lower)
            ci_upper = float(upper)

    if not isinstance(sample, dict):
        raise ValueError("sample.json 顶层不是对象")
    iters = sample.get("iters")
    times = sample.get("times")
    if not isinstance(iters, list) or not isinstance(times, list):
        raise ValueError("sample.json 必须包含 iters 与 times 数组")
    if not iters or len(iters) != len(times):
        raise ValueError("sample.json iters/times 必须非空且长度一致")

    unit_times = []
    for index, (iterations, elapsed) in enumerate(zip(iters, times)):
        if not _is_finite_positive(iterations):
            raise ValueError(f"sample.json iters[{index}] 必须为正有限数")
        if not _is_finite_positive(elapsed):
            raise ValueError(f"sample.json times[{index}] 必须为正有限数")
        unit_times.append(float(elapsed) / float(iterations))

    ordered = sorted(unit_times)
    return {
        "median_ns": median,
        "median_ci_lower_ns": ci_lower,
        "median_ci_upper_ns": ci_upper,
        "sample_count": len(unit_times),
        "sample_iteration_mean_p95_ns": _percentile(ordered, 0.95),
        "sample_iteration_mean_p99_ns": _percentile(ordered, 0.99),
    }


def _fallback_full_id(benchmark):
    full_id = benchmark.get("full_id")
    if isinstance(full_id, str) and full_id:
        return full_id
    group_id = benchmark.get("group_id")
    function_id = benchmark.get("function_id")
    if isinstance(group_id, str) and group_id:
        if isinstance(function_id, str) and function_id:
            return f"{group_id}/{function_id}"
        return group_id
    return None


def _build_entry(expected, benchmark, metrics):
    full_id = expected["full_id"] if expected else _fallback_full_id(benchmark)
    base = {
        "full_id": full_id,
        "group_id": benchmark.get("group_id")
        if isinstance(benchmark.get("group_id"), str)
        else (expected or {}).get("group_id"),
        "function_id": benchmark.get("function_id")
        if isinstance(benchmark.get("function_id"), str)
        else (expected or {}).get("function_id"),
        "category": expected["category"] if expected else "unclassified",
        "path_role": expected["path_role"] if expected else "未登记基准（仅原始数据）",
        "entities": expected.get("entities") if expected else None,
        "window_ticks": expected.get("window_ticks") if expected else None,
        "observer_count": expected.get("observer_count") if expected else None,
        "scenario": expected.get("scenario") if expected else None,
        "layout": expected.get("layout") if expected else None,
        "fusion": expected.get("fusion") if expected else None,
        "reference_full_id": expected.get("reference_full_id") if expected else None,
        "reference_kind": expected.get("reference_kind") if expected else None,
        "is_reference": expected.get("is_reference", False) if expected else False,
    }
    entry = dict(base)
    entry.update(metrics)

    entities = entry.get("entities")
    window_ticks = entry.get("window_ticks")
    observer_count = entry.get("observer_count")
    median = entry["median_ns"]
    entry["per_entity_ns"] = median / entities if entities else None
    entry["per_entity_tick_ns"] = (
        median / (entities * window_ticks)
        if entities and window_ticks
        else None
    )
    entry["per_entity_observer_ns"] = (
        median / (entities * observer_count)
        if entities and observer_count
        else None
    )
    entry["reference_ratio_median"] = None
    entry["reference_ratio_status"] = None
    if expected and not expected.get("reference_full_id"):
        entry["reference_ratio_status"] = "no_comparable_reference"
    return entry


def _measurement_model():
    return {
        "median": "Criterion estimates.json median.point_estimate (nanoseconds).",
        "sample_percentiles": (
            "sample.json unit iteration time = times[i] / iters[i] (ns); "
            "P95/P99 are quantiles of those per-sample mean iteration times, "
            "NOT per-tick or per-iteration tail latency."
        ),
        "percentile_method": (
            "linear interpolation on sorted sample iteration means: "
            "index = (sample_count - 1) * q"
        ),
        "per_entity": (
            "median / entities; for rule_settlement and layout_fusion iterations "
            "cover a fixed 5-tick window, per_entity_tick_ns divides by "
            "entities * window_ticks; observer per_entity_observer_ns divides by "
            "entities * observer_count."
        ),
        "reference_ratio": (
            "median / reference_path median; <1 means faster than the designated "
            "reference, >1 slower. Scaling references for observers are not "
            "optimization release references."
        ),
    }


def _build_jit_acceptance(by_id):
    scenarios = []
    for entities in RULE_SIZES:
        for case in RULE_CASES:
            group_id = f"rule_settlement/n{entities}/{case}"
            jit_id = f"{group_id}/runtime_jit"
            handwritten_id = f"{group_id}/handwritten_native"
            jit = by_id.get(jit_id)
            handwritten = by_id.get(handwritten_id)
            missing_ids = [
                full_id
                for full_id, entry in ((jit_id, jit), (handwritten_id, handwritten))
                if entry is None
            ]
            row = {
                "group_id": group_id,
                "entities": entities,
                "scenario": case,
                "runtime_jit_full_id": jit_id,
                "handwritten_native_full_id": handwritten_id,
                "missing_full_ids": missing_ids,
                "runtime_jit_median_ns": None,
                "handwritten_native_median_ns": None,
                "ratio": None,
                "limit": JIT_ACCEPTANCE_MAX_RATIO,
                "passed": False,
                "status": "missing" if missing_ids else "fail",
            }
            if not missing_ids:
                jit_median = jit["median_ns"]
                handwritten_median = handwritten["median_ns"]
                row["runtime_jit_median_ns"] = jit_median
                row["handwritten_native_median_ns"] = handwritten_median
                if _is_finite_positive(jit_median) and _is_finite_positive(
                    handwritten_median
                ):
                    ratio = jit_median / handwritten_median
                    row["ratio"] = ratio
                    row["passed"] = ratio <= JIT_ACCEPTANCE_MAX_RATIO
                    row["status"] = "pass" if row["passed"] else "fail"
                else:
                    row["status"] = "invalid"
            scenarios.append(row)
    passed = bool(scenarios) and all(row["passed"] for row in scenarios)
    return {
        "name": "runtime_jit_vs_handwritten_native",
        "metric": "同轮同场景 runtime_jit 中位数 / handwritten_native 中位数",
        "max_ratio": JIT_ACCEPTANCE_MAX_RATIO,
        "passed": passed,
        "passed_count": sum(1 for row in scenarios if row["passed"]),
        "scenario_count": len(scenarios),
        "missing_count": sum(1 for row in scenarios if row["status"] == "missing"),
        "scenarios": scenarios,
    }


def _release_section(missing_expected, invalid, benchmarks):
    reasons = [
        "规则执行按同轮手写耗时的 1.2 倍验收；整体发布还需其他门禁，本工具不自动放行。",
        "本报告只汇总本次 Criterion 参考采集，未复核多轮可重复性、波动范围、正确性门禁或指令数结果；优化放行须人工评审。",
    ]
    if missing_expected:
        ids = ", ".join(item["full_id"] for item in missing_expected)
        reasons.append(f"缺少预期基准数据 {len(missing_expected)} 项：{ids}")
    if invalid:
        reasons.append(f"存在无效或损坏的基准数据 {len(invalid)} 项（详见 invalid）。")
    return {
        "approved": False,
        "automatic_approval": False,
        "thresholds_configured": False,
        "reasons": reasons,
        "measured_count": len(benchmarks),
    }


def build_report(criterion_dir):
    expected = build_expected()
    expected_by_id = {item["full_id"]: item for item in expected}
    benchmarks = []
    invalid = []
    unexpected_ids = []
    parsed_ids = {}

    criterion_dir = Path(criterion_dir)
    if criterion_dir.is_dir():
        new_dirs = sorted(path for path in criterion_dir.rglob("new") if path.is_dir())
        for new_dir in new_dirs:
            benchmark_file = new_dir / "benchmark.json"
            estimates_file = new_dir / "estimates.json"
            sample_file = new_dir / "sample.json"
            if not any(
                path.is_file()
                for path in (benchmark_file, estimates_file, sample_file)
            ):
                continue
            rel = new_dir.relative_to(criterion_dir)
            if not benchmark_file.is_file():
                invalid.append(
                    {
                        "path": str(rel),
                        "reason": "缺少 benchmark.json（存在 estimates.json 或 sample.json）",
                    }
                )
                continue
            benchmark, error = _read_json(benchmark_file)
            if error is not None or not isinstance(benchmark, dict):
                invalid.append(
                    {
                        "path": str(rel),
                        "reason": f"benchmark.json 读取/解析失败: {error or '顶层不是对象'}",
                    }
                )
                continue
            full_id = _fallback_full_id(benchmark)
            if not full_id:
                invalid.append(
                    {
                        "path": str(rel),
                        "reason": "benchmark.json 缺少 full_id/group_id",
                    }
                )
                continue
            if full_id in parsed_ids:
                invalid.append(
                    {
                        "full_id": full_id,
                        "path": str(rel),
                        "reason": f"重复的 full_id（首次出现于 {parsed_ids[full_id]}）",
                    }
                )
                continue
            parsed_ids[full_id] = str(rel)

            missing_files = []
            if not estimates_file.is_file():
                missing_files.append("estimates.json")
            if not sample_file.is_file():
                missing_files.append("sample.json")
            if missing_files:
                invalid.append(
                    {
                        "full_id": full_id,
                        "path": str(rel),
                        "reason": f"缺少 Criterion new/ 文件: {', '.join(missing_files)}",
                    }
                )
                continue

            estimates, error = _read_json(estimates_file)
            if error is not None:
                invalid.append(
                    {
                        "full_id": full_id,
                        "path": str(rel),
                        "reason": f"estimates.json 读取/解析失败: {error}",
                    }
                )
                continue
            sample, error = _read_json(sample_file)
            if error is not None:
                invalid.append(
                    {
                        "full_id": full_id,
                        "path": str(rel),
                        "reason": f"sample.json 读取/解析失败: {error}",
                    }
                )
                continue
            try:
                metrics = _extract_metrics(estimates, sample)
            except ValueError as exc:
                invalid.append(
                    {
                        "full_id": full_id,
                        "path": str(rel),
                        "reason": str(exc),
                    }
                )
                continue

            spec = expected_by_id.get(full_id)
            if spec is None:
                unexpected_ids.append(full_id)
            benchmarks.append(_build_entry(spec, benchmark, metrics))

    by_id = {entry["full_id"]: entry for entry in benchmarks}
    order_by_id = {item["full_id"]: item["order"] for item in expected}
    benchmarks.sort(
        key=lambda entry: (
            0 if entry["full_id"] in order_by_id else 1,
            order_by_id.get(entry["full_id"], 10**9),
            entry["full_id"],
        )
    )

    for entry in benchmarks:
        reference_id = entry.get("reference_full_id")
        if not reference_id:
            continue
        reference = by_id.get(reference_id)
        if reference is None:
            entry["reference_ratio_median"] = None
            entry["reference_ratio_status"] = "reference_missing"
            continue
        reference_median = reference["median_ns"]
        if not _is_finite_positive(reference_median):
            entry["reference_ratio_median"] = None
            entry["reference_ratio_status"] = "reference_invalid"
            continue
        entry["reference_ratio_median"] = entry["median_ns"] / reference_median
        entry["reference_ratio_status"] = "ok"

    missing_expected = []
    for item in expected:
        if item["full_id"] not in parsed_ids:
            missing_expected.append(
                {
                    "full_id": item["full_id"],
                    "category": item["category"],
                    "group_id": item["group_id"],
                    "function_id": item["function_id"],
                }
            )

    return {
        "schema_version": SCHEMA_VERSION,
        "source": {
            "criterion_dir": str(criterion_dir),
            "artifact_pattern": "**/new/{benchmark,estimates,sample}.json",
        },
        "measurement_model": _measurement_model(),
        "expected_count": len(expected),
        "measured_count": len(benchmarks),
        "missing_expected": missing_expected,
        "invalid": invalid,
        "unexpected": sorted(unexpected_ids),
        "benchmarks": benchmarks,
        "jit_acceptance": _build_jit_acceptance(by_id),
        "release": _release_section(missing_expected, invalid, benchmarks),
    }


def _format_ns(value):
    if value is None:
        return "—"
    value = float(value)
    if not math.isfinite(value):
        return "—"
    if abs(value) >= 1e9:
        return f"{value / 1e9:.3f} s"
    if abs(value) >= 1e6:
        return f"{value / 1e6:.3f} ms"
    if abs(value) >= 1e3:
        return f"{value / 1e3:.3f} µs"
    return f"{value:.1f} ns"


def _format_ratio(value):
    if value is None:
        return "—"
    return f"{float(value):.3f}×"


def _md_escape(value):
    return str(value).replace("|", "\\|").replace("\n", " ")


def _render_table(entries):
    lines = [
        "| 组 | 函数 | 角色 | 中位数 | 样本均值 P95 | 样本均值 P99 | 每实体 | 每实体·tick | 每实体·观察者 | 参考比值 |",
        "|---|---|---|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for entry in entries:
        lines.append(
            "| "
            + " | ".join(
                [
                    _md_escape(entry.get("group_id") or "—"),
                    _md_escape(entry.get("function_id") or "—"),
                    _md_escape(entry.get("path_role") or "—"),
                    _format_ns(entry.get("median_ns")),
                    _format_ns(entry.get("sample_iteration_mean_p95_ns")),
                    _format_ns(entry.get("sample_iteration_mean_p99_ns")),
                    _format_ns(entry.get("per_entity_ns")),
                    _format_ns(entry.get("per_entity_tick_ns")),
                    _format_ns(entry.get("per_entity_observer_ns")),
                    _format_ratio(entry.get("reference_ratio_median")),
                ]
            )
            + " |"
        )
    return lines


def render_markdown(report):
    lines = [
        "# 模拟参考基准摘要（Criterion 墙钟）",
        "",
        "> 仅读取 Criterion `new/{benchmark,estimates,sample}.json`；不运行基准、不自动放行。",
        "",
        "## 口径",
        "",
        "- **中位数**：`estimates.json` 的 `median.point_estimate`。",
        "- **样本均值 P95 / P99**：`sample.json` 中每个样本单位迭代耗时 = `times[i] / iters[i]`，再对这些样本迭代均值取分位（线性插值）。**这是样本均值的分位，不是单 tick / 单次迭代尾延迟。**",
        "- **每实体**：中位数 / 实体数；规则结算与布局融合每次迭代覆盖固定 5 步窗口，`每实体·tick` = 中位数 / (实体数 × 5)。",
        "- **观察者**：固定 128 个主体，`每实体·观察者` = 中位数 / (128 × 观察者数)；`observers1` 是缩放参考，不是优化放行参考。",
        "- **参考比值**：中位数 / 指定参考路径中位数，仅作参考；不构成放行结论。",
        "",
        "## 放行状态",
        "",
        "**未放行**（`approved=false`，`automatic_approval=false`，`thresholds_configured=false`）。",
        "",
    ]
    for reason in report["release"]["reasons"]:
        lines.append(f"- {reason}")
    acceptance = report["jit_acceptance"]
    lines.extend(
        [
            "",
            f"## JIT 验收（runtime_jit / handwritten_native ≤ {acceptance['max_ratio']}）",
            "",
            (
                f"**整体：达标**（{acceptance['passed_count']}/{acceptance['scenario_count']} 场景）"
                if acceptance["passed"]
                else f"**整体：未达标**（{acceptance['passed_count']}/{acceptance['scenario_count']} 场景达标，"
                f"缺失 {acceptance['missing_count']} 场景；缺失不能通过）"
            ),
            "",
            "| 规模 | 场景 | runtime_jit 中位数 | handwritten_native 中位数 | 比值 | 状态 |",
            "|---:|---|---:|---:|---:|---|",
        ]
    )
    for row in acceptance["scenarios"]:
        status = {"pass": "通过", "fail": "超标", "missing": "缺失（不通过）"}.get(
            row["status"], "无效（不通过）"
        )
        lines.append(
            "| "
            + " | ".join(
                [
                    str(row["entities"]),
                    _md_escape(row["scenario"]),
                    _format_ns(row.get("runtime_jit_median_ns")),
                    _format_ns(row.get("handwritten_native_median_ns")),
                    _format_ratio(row.get("ratio")),
                    status,
                ]
            )
            + " |"
        )
    lines.extend(["", "## 缺失 / 无效数据", ""])
    if not report["missing_expected"] and not report["invalid"]:
        lines.append("未发现缺失或无效的预期基准数据。")
    else:
        if report["missing_expected"]:
            lines.append(
                f"缺失预期基准（{len(report['missing_expected'])} 项）："
            )
            for item in report["missing_expected"]:
                lines.append(f"- `{item['full_id']}`")
        if report["invalid"]:
            lines.append(f"无效/损坏数据（{len(report['invalid'])} 项）：")
            for item in report["invalid"]:
                name = item.get("full_id") or item.get("path") or "unknown"
                lines.append(f"- `{name}`：{item['reason']}")

    for category, title in CATEGORY_TITLES:
        entries = [
            entry
            for entry in report["benchmarks"]
            if entry["category"] == category
        ]
        lines.extend(["", f"## {title}", ""])
        if entries:
            lines.extend(_render_table(entries))
        else:
            lines.append("（无数据）")

    unclassified = [
        entry
        for entry in report["benchmarks"]
        if entry["category"] == "unclassified"
    ]
    if unclassified:
        lines.extend(["", "## 未登记基准（仅原始数据）", ""])
        lines.extend(_render_table(unclassified))

    lines.append("")
    return "\n".join(lines)


def write_outputs(report, output_dir):
    output_dir = Path(output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)
    json_path = output_dir / "simulation-summary.json"
    markdown_path = output_dir / "simulation-summary.md"
    json_path.write_text(
        json.dumps(report, ensure_ascii=False, indent=2, allow_nan=False) + "\n",
        encoding="utf-8",
    )
    markdown_path.write_text(render_markdown(report), encoding="utf-8")
    return markdown_path, json_path


def exit_code_for(report, strict):
    if strict and (report["missing_expected"] or report["invalid"]):
        return 1
    return 0


def _write_fixture_benchmark(root, spec, median, iters, times):
    new_dir = root / f"fixture_{spec['order']:03d}" / "new"
    new_dir.mkdir(parents=True)
    benchmark = {
        "group_id": spec["group_id"],
        "function_id": spec["function_id"],
        "value_str": None,
        "throughput": None,
        "full_id": spec["full_id"],
        "directory_name": spec["full_id"].replace("/", "_"),
        "title": spec["full_id"],
    }
    estimate = {
        "confidence_interval": {
            "confidence_level": 0.95,
            "lower_bound": median * 0.9,
            "upper_bound": median * 1.1,
        },
        "point_estimate": median,
        "standard_error": median * 0.01,
    }
    estimates = {
        "mean": estimate,
        "median": estimate,
        "median_abs_dev": estimate,
        "slope": None,
        "std_dev": estimate,
    }
    sample = {
        "sampling_mode": "Flat",
        "iters": iters,
        "times": times,
    }
    (new_dir / "benchmark.json").write_text(
        json.dumps(benchmark), encoding="utf-8"
    )
    (new_dir / "estimates.json").write_text(
        json.dumps(estimates), encoding="utf-8"
    )
    (new_dir / "sample.json").write_text(json.dumps(sample), encoding="utf-8")
    return new_dir


def run_self_test():
    expected = build_expected()
    assert len(expected) == 57, f"expected 57 real benchmark ids, got {len(expected)}"
    expected_by_id = {item["full_id"]: item for item in expected}
    assert "rule_settlement/n1000/low_1pct/runtime_generic" in expected_by_id
    assert "rule_settlement/n1000/low_1pct/runtime_jit" in expected_by_id
    assert "variants/n1000/aligned_compact_fused" in expected_by_id
    assert "snapshot/n4096/capture_entities_archetype_cached" in expected_by_id
    assert "observer_projection/observers32/transfer/publish_frame" in expected_by_id

    special_id = "rule_settlement/n1000/low_1pct/runtime_generic"
    precompiled_id = "rule_settlement/n1000/low_1pct/runtime_precompiled"
    jit_id = "rule_settlement/n1000/low_1pct/runtime_jit"
    handwritten_id = "rule_settlement/n1000/low_1pct/handwritten_native"

    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp) / "criterion"
        paths = {}
        for spec in expected:
            base = 1000.0 + spec["order"]
            median = base * 2.0
            iters = [1.0, 2.0, 3.0]
            times = [base, base * 2.0 * 1.1, base * 3.0 * 0.9]
            if spec["full_id"] == special_id:
                median = 175.0
                iters = [1.0, 2.0, 4.0, 1.0]
                times = [100.0, 400.0, 900.0, 150.0]
            elif spec["full_id"] == precompiled_id:
                median = 350.0
            elif spec["full_id"] == jit_id:
                median = 105.0
            elif spec["full_id"] == handwritten_id:
                median = 87.5
            paths[spec["full_id"]] = _write_fixture_benchmark(
                root, spec, median, iters, times
            )

        report = build_report(root)
        assert not report["missing_expected"], report["missing_expected"]
        assert not report["invalid"], report["invalid"]
        assert report["measured_count"] == 57
        by_id = {entry["full_id"]: entry for entry in report["benchmarks"]}
        special = by_id[special_id]
        assert math.isclose(special["median_ns"], 175.0)
        assert math.isclose(special["sample_iteration_mean_p95_ns"], 221.25)
        assert math.isclose(special["sample_iteration_mean_p99_ns"], 224.25)
        assert math.isclose(special["per_entity_ns"], 175.0 / 1000.0)
        assert math.isclose(special["per_entity_tick_ns"], 175.0 / 5000.0)
        assert math.isclose(
            by_id[precompiled_id]["reference_ratio_median"], 2.0
        )
        assert math.isclose(by_id[jit_id]["reference_ratio_median"], 0.6)
        assert math.isclose(
            by_id[handwritten_id]["reference_ratio_median"], 0.5
        )
        observer = by_id["observer_projection/observers8/full/publish_frame"]
        assert observer["reference_kind"] == "scaling_reference"
        assert observer["reference_ratio_status"] == "ok"
        assert report["release"]["approved"] is False
        assert report["release"]["automatic_approval"] is False
        assert report["release"]["thresholds_configured"] is False
        assert report["release"]["reasons"]
        acceptance = report["jit_acceptance"]
        assert acceptance["scenario_count"] == 6
        assert acceptance["passed_count"] == 6
        assert acceptance["passed"] is True
        assert acceptance["missing_count"] == 0
        special_row = next(
            row for row in acceptance["scenarios"] if row["group_id"] == "rule_settlement/n1000/low_1pct"
        )
        assert math.isclose(special_row["ratio"], 1.2)
        assert special_row["passed"] is True
        markdown = render_markdown(report)
        assert "未放行" in markdown
        assert "整体：达标" in markdown
        assert "不是单 tick" in markdown
        assert exit_code_for(report, strict=True) == 0

        output_dir = Path(tmp) / "out"
        markdown_path, json_path = write_outputs(report, output_dir)
        assert markdown_path.is_file() and json_path.is_file()
        loaded = json.loads(json_path.read_text(encoding="utf-8"))
        assert loaded["schema_version"] == SCHEMA_VERSION
        assert loaded["release"]["approved"] is False

        missing_id = "snapshot/n1/encode"
        shutil.rmtree(paths[missing_id])
        invalid_id = "observer_projection/observers8/full/publish_frame"
        (paths[invalid_id] / "sample.json").write_text(
            json.dumps({"sampling_mode": "Flat", "iters": [], "times": []}),
            encoding="utf-8",
        )
        damaged = build_report(root)
        assert any(
            item["full_id"] == missing_id for item in damaged["missing_expected"]
        )
        assert any(item.get("full_id") == invalid_id for item in damaged["invalid"])
        assert exit_code_for(damaged, strict=True) == 1
        assert exit_code_for(damaged, strict=False) == 0
        shutil.rmtree(paths[jit_id])
        missing_jit = build_report(root)
        assert missing_jit["jit_acceptance"]["passed"] is False
        missing_row = next(
            row
            for row in missing_jit["jit_acceptance"]["scenarios"]
            if row["group_id"] == "rule_settlement/n1000/low_1pct"
        )
        assert missing_row["status"] == "missing"
        assert missing_row["passed"] is False


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="run embedded stdlib self-test on synthetic Criterion JSON fixtures",
    )
    parser.add_argument(
        "--criterion-dir",
        type=Path,
        default=Path("target/criterion"),
        help="Criterion output root (default: target/criterion)",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        default=Path("target/criterion-reference"),
        help="directory for simulation-summary.{md,json}",
    )
    parser.add_argument(
        "--strict",
        action="store_true",
        help="exit nonzero when expected benchmarks are missing or invalid (outputs still written)",
    )
    args = parser.parse_args(argv)

    if args.self_test:
        run_self_test()
        print("simulation_report self-test ok")
        return 0

    report = build_report(args.criterion_dir)
    markdown_path, json_path = write_outputs(report, args.output_dir)
    print(
        f"wrote {markdown_path} and {json_path}; "
        f"measured={report['measured_count']}/{report['expected_count']} "
        f"missing={len(report['missing_expected'])} invalid={len(report['invalid'])}"
    )
    return exit_code_for(report, args.strict)


if __name__ == "__main__":
    sys.exit(main())
