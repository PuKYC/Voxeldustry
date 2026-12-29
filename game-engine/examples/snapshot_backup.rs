//! M9 §13.3 快照槽位备份、重新打开与回退演练工具。
//!
//! 只通过 `game_engine::snapshot` 的公开备份接口操作独立新槽：
//! 目标必须是尚不存在或空的新目录，源槽位只读且任何错误都不会被覆盖。
//! 本工具不会修改默认存档写入路径，也不执行旧存档迁移。

use std::path::Path;

use game_engine::snapshot::{backup_and_reopen, reopen_backup, rollback_drill, ReopenedBackup};

fn main() {
    if let Err(error) = run() {
        eprintln!("诊断: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = arguments.first().map(String::as_str) else {
        print_usage();
        return Err("缺少子命令".to_string());
    };
    if matches!(command, "-h" | "--help") {
        print_usage();
        return Ok(());
    }
    match command {
        "backup" => {
            let [_, source, target] = arguments.as_slice() else {
                return Err("用法: snapshot_backup backup <源槽位> <新的空备份目标>".to_string());
            };
            let reopened = backup_and_reopen(Path::new(source), Path::new(target))
                .map_err(|error| error.to_string())?;
            print_verified("备份并重新打开", &reopened);
            Ok(())
        }
        "reopen" => {
            let [_, root, generation] = arguments.as_slice() else {
                return Err("用法: snapshot_backup reopen <备份槽位> <期望源代次>".to_string());
            };
            let generation: u64 = generation
                .parse()
                .map_err(|_| format!("无效源代次 {generation}，必须为正整数"))?;
            let reopened =
                reopen_backup(Path::new(root), generation).map_err(|error| error.to_string())?;
            print_verified("重新打开校验", &reopened);
            Ok(())
        }
        "rollback" => {
            let [_, source, target] = arguments.as_slice() else {
                return Err("用法: snapshot_backup rollback <源槽位> <新的空回退目标>".to_string());
            };
            let reopened = rollback_drill(Path::new(source), Path::new(target))
                .map_err(|error| error.to_string())?;
            print_verified("回退演练并重新打开", &reopened);
            Ok(())
        }
        "drill" => {
            let [_, source, backup_target, rollback_target] = arguments.as_slice() else {
                return Err(
                    "用法: snapshot_backup drill <源槽位> <新的空备份目标> <新的空回退目标>"
                        .to_string(),
                );
            };
            let backup = backup_and_reopen(Path::new(source), Path::new(backup_target))
                .map_err(|error| error.to_string())?;
            print_verified("当前代备份", &backup);
            let rollback = rollback_drill(Path::new(source), Path::new(rollback_target))
                .map_err(|error| error.to_string())?;
            print_verified("上一代回退演练", &rollback);
            println!("发布回退演练: 通过");
            Ok(())
        }
        other => Err(format!("未知子命令 {other}；使用 --help 查看用法")),
    }
}

fn print_verified(action: &str, reopened: &ReopenedBackup) {
    println!("{action}: 通过");
    println!(
        "  类别={:?} 源代次={} 目标代次={} 规范字节={} 摘要={:016x}",
        reopened.metadata.kind,
        reopened.metadata.source_generation,
        reopened.info.generation,
        reopened.metadata.canonical_len,
        reopened.metadata.digest,
    );
    println!(
        "  目标当前代={} 上代={:?}",
        reopened.info.generation, reopened.info.previous_generation
    );
}

fn print_usage() {
    println!(
        "用法: snapshot_backup <子命令> ...\n\
         子命令:\n\
           backup <源槽位> <新的空备份目标>             备份当前代并重新打开校验\n\
           reopen <备份槽位> <期望源代次>              只读重新打开并校验代次/规范字节/摘要\n\
           rollback <源槽位> <新的空回退目标>          写入上一代到新目标并重新打开校验\n\
           drill <源槽位> <新的空备份目标> <新的空回退目标>  当前代备份 + 上一代回退演练\n\
         目标必须是尚不存在或空的新目录；源槽位绝不写入，失败时原档保持不变。"
    );
}
