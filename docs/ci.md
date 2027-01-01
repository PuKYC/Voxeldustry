# CI 与发布（GitHub Actions）

本文档描述仓库的持续集成与发布流程，以及本地复现方式。

## 1. 总览

| 工作流 | 触发 | 内容 |
| --- | --- | --- |
| [ci.yml](<../.github/workflows/ci.yml>) | 每次 push（任意分支）、PR、每日 03:17 UTC（默认分支） | `scope` 先分类变更并跑轻量静态核查；按变更范围分层执行 Lint、测试、Godot **debug** 构建/导出与流式探针。纯文档跳过重作业 |
| `.github/workflows/release.yml` | 推送 `v*` tag，或手动 `workflow_dispatch` | Rust **release** 构建 + Godot **release** 导出，汇总为 GitHub Release |
| `.github/workflows/generate-android-keystore.yml` | 手动 `workflow_dispatch` | 一次性生成 Android release keystore，并（可选）自动写入 Secrets |
| `.github/workflows/perf.yml` | 改动 Cargo/共享依赖（`Cargo.toml`、`Cargo.lock`、`.cargo/**`、`rust-toolchain*`、`vendor/**`）、`crates/**`、`game-core/**`、`game-engine/**`、`tools/simulation_report.py` 或工作流/脚本的 PR / push 到 `main`，或手动触发 | 性能门禁：criterion 墙钟 A/B + gungraun 指令数 |
| `.github/workflows/rule-matrix.yml` | 改动共享依赖、`crates/**`、`game-core/**`、`game-engine/**`、`tools/rule_matrix.py` 或工作流的 push 到 `main`，或手动触发 | 旧规则固定步性能矩阵（`tools/rule_matrix.py`） |

各构建配置的依赖、平台、命令与检查项见[支持矩阵](开发指南/支持矩阵.md)（任务 1.4 / E11、E14、E17）。

runner 镜像并不统一：`scope`、`lint`、`perf`、`test` 的 Linux leg、`gdext` 的 Android leg、`release` 的 Linux arm64 / Windows / Android leg 用 `ubuntu-24.04`；`gdext` 的 Linux 两腿、`godot` 导出 job、`streaming` 与 `release` 的 Linux x86_64 leg 用 `ubuntu-22.04`；`test` 另有 `windows-2022` 与 `macos-latest`。Godot 由 `chickensoft-games/setup-godot` 安装到 runner。

## 2. 版本固定

改动时三者要一起改：

| 项 | 位置 | 当前值 |
| --- | --- | --- |
| Rust 工具链 | `rust-toolchain.toml` 的 `channel`、各 workflow 的 `RUST_TOOLCHAIN`，以及 `Cargo.toml` 的 `workspace.package.rust-version` | `1.95` |
| Godot（编辑器/导出模板） | 各 workflow 的 `GODOT_VERSION`（`setup-godot`） | `4.7.2` |
| Godot 项目特性 | `godot-project/project.godot` 的 `config/features` | `4.7` |

> `godot-project/main.gdextension` 用 `compatibility_minimum = 4.2`，Rust 侧 `godot = { features = ["api-4-2"] }`：
> 扩展按 4.2 API 编译，可被更高版本 Godot 加载，因此“兼容旧 Godot”无需额外处理。

> ActorRuntime 在根 `Cargo.toml` 固定到明确的 `rev`，与 `Cargo.lock` 的 `source`（`?rev=<commit>#<commit>`）保持一致。
> 各 workflow 的 cargo 构建、测试、基准命令（含 `build.sh` 与 `.github/scripts/perf/ab.sh` 内的 cargo 调用）统一带 `--locked`；`cargo fmt` 不读写锁文件，不加该参数。

## 3. 动态库路径约定

`build.sh` 把产物复制到 **Godot 项目内**：

```
godot-project/bin/<debug|release>/<prefix>godot_client_ext_<os>_<arch>.<ext>
```

例如 `godot-project/bin/debug/libgodot_client_ext_linux_x86_64.so`。
`godot-project/main.gdextension` 里全部用 `res://bin/<debug|release>/...` 引用。

debug 与 release 分目录存放，避免同名互相覆盖。`godot-project/bin/`、`/build/`、`/.android-keystore/` 均已 gitignore。

`./build.sh` 常用参数：

| 命令 | 说明 |
| --- | --- |
| `bash ./build.sh` | 原生 debug |
| `bash ./build.sh --release` | 原生 release |
| `bash ./build.sh --target <triple>` | 指定 target |
| `bash ./build.sh --all` | 所有已映射平台（任一失败即中止） |
| `bash ./build.sh --dest <dir>` | 自定义输出根目录（默认 `godot-project/bin`） |

环境变量：`CARGO_CMD`（可设为 `cross`）、`NDK_ABI`（设置后用 `cargo ndk -t <abi>` 构建 Android）。

## 4. CI（.github/workflows/ci.yml）

六个 job（`scope`、`lint`、`test`、`gdext`、`godot`、`streaming`）；`scope` 的检查名沿用原 `Streaming probe gate`，兼容既有 required checks。工作流保持在所有 push/PR/夜间触发，不使用 workflow 级 `paths` 过滤；`scope` 始终运行并输出变更分类，重作业用 job 级 `if` 跳过。纯文档变更（`docs/**` 或任意 `*.md`）只运行 `scope` 的静态核查，其余重作业跳过；由于没有 workflow 级路径过滤，必需检查不会被卡在 pending。`scope` 同时校验 `ci_scope.py` 自测与 `tools/support_matrix_check.py`（只读 Python 静态检查）。

- `scope`（`ubuntu-24.04`，始终运行，检查名 `Streaming probe gate`）：检出 `fetch-depth: 2`，PR 比较 `HEAD^1..HEAD`，push 比较 `github.event.before..HEAD`（新分支、强推或无法取得变更列表时按完整范围运行），夜间视为完整范围。分类使用 `git -c core.quotepath=false diff --name-only --no-renames`：中文路径不被转义，重命名保留删除侧（例如代码移入 `docs/` 仍触发代码范围）。分类输出 `docs_only`、`code`、`simulation`、`extension`、`streaming`；共享依赖（`Cargo.toml`、`Cargo.lock`、`.cargo/**`、`rust-toolchain*`、`vendor/**`、`build.sh`、本工作流/校验脚本等）进入对应重作业范围，避免遗漏。
- `lint`（`ubuntu-24.04`，阻塞）：仅在 `code == true` 时运行；安装 Rust `1.95` + rustfmt/clippy，跑 `cargo fmt --all --check` 与
  `cargo clippy --locked --keep-going --workspace --all-targets -- -D warnings`。普通开发分支 push（非 `main`、非 `ci/*`）在本 job 内额外执行
  `cargo check --locked --workspace --all-targets --exclude godot-client-ext` 作为基础编译；PR/main/`ci/*` 验收分支 push/夜间由测试矩阵覆盖。
- `test`（矩阵：`linux-x86_64`/`ubuntu-24.04`、`windows-x86_64`/`windows-2022`、`macos-arm64`/`macos-latest`）：
  仅在非文档代码变更且为 PR、`main` push、`ci/*` 验收分支 push 或夜间时运行；普通开发分支 push 不跑测试矩阵。
  每个平台保留 `cargo test --locked --no-fail-fast --workspace --exclude godot-client-ext`；`game-core` 不再定义 Cargo Feature，固定编入 physics/voxel/actor/net，其 `compiled_net`、`compiled_motion`、`remote_projection` 等网络集成测试随这一默认 workspace 测试在三平台执行，不再有单独的 `game-core --all-features` 步骤或等价的 `--no-default-features` 重复子集。Linux x86_64 同一项内在 `simulation` 变更或 `main`/夜间时追加：
  - `cargo test --locked -p game-engine --no-default-features --features net,jit --lib --test projection_loopback`（保留 `game-engine` 独立可选 `net` 验证）；
  - `cargo check --locked -p game-engine --no-default-features --all-targets`、
    `cargo test --locked -p game-engine --no-default-features --lib backend_contract`、
    `cargo test --locked -p game-engine --no-default-features --features jit --lib`、`bash tools/spatial_free_host.sh`（`game-engine` 最小构建与可选 feature 隔离）；
  - API4 诊断/执行计划/schema 检查、snapshot CLI 备份/回滚演练。
  所有平台的 `Replay saved rules with 1, 2, 4 and 8 threads` 同样在 `simulation` 变更或 `main`/夜间运行。
- `gdext`（矩阵，仅在 `extension` 变更且为 PR、`main` push、`ci/*` 验收分支 push 或夜间时运行；普通开发分支 push 不构建扩展）：
  - `linux-x86_64`、`linux-arm64`：`ubuntu-22.04`，前者 `cargo`，后者 `cross`；
  - `android`：`ubuntu-24.04`，`cargo-ndk` 依次编 `aarch64-linux-android` + `armv7-linux-androideabi`，
    额外装 JDK 17 与 NDK `r28b`；
  - 全部走 `bash ./build.sh`，产物 `godot-project/bin/debug/`，按 `gdext-debug-<name>` 上传 artifact。
  - Windows（MinGW）/ macOS 两腿在矩阵里是**注释掉的模板**，尚未启用。
- `godot`（`ubuntu-22.04`，`needs: [scope, gdext]`，矩阵，条件同 `gdext`）：先合并所有 `gdext-debug-*` artifact，
  装 Godot 4.7.2 + 导出模板，再按预设导出 debug 构建：

| name | preset | 产物 |
| --- | --- | --- |
| `linux-x86_64` | `Linux x86_64` | `build/linux/game.x86_64` |
| `linux-arm64` | `Linux arm64` | `build/linux/game.arm64` |
| `android-apk` | `Android arm64` | `build/android/game.apk`（export_format 0） |
| `android-aab` | `Android arm64` | `build/android/game.aab`（export_format 1） |

导出前各腿执行 headless 检查：`gen_class_cache.gd`、`voxel_material_check.gd`、`voxel_shader_check.gd`、`voxel_binding_check.gd`；`linux-x86_64` 腿另执行 `compiled_survival_smoke.gd` 与 `bash tools/ui_check.sh --snapshot`（独立用户数据目录内跑静态 UI 检查、`rule_trace_check.gd` 与 `compiled_survival_snapshot_test.gd`）。各腿最后重跑材质 bake 并比对 `godot-project/bevy_client/voxel_material` 无差异。

**流式存档探针**是独立 job `streaming`（不挂在 debug 导出链路上）：

- 由 `scope` 输出的 `streaming` 决定是否运行：夜间必跑；PR、`main` push、`ci/*` 验收分支 push 在改动扩展/共享依赖路径（`crates/`、`game-core/`、`game-engine/`、`godot-client-ext/`、`godot-project/`、Cargo、`.cargo/`、工具链、`vendor/`、`build.sh`、`tools/ui_check.sh`、本工作流等）时运行；普通开发分支 push 不运行。原 `Streaming probe gate` 检查名由始终运行的 `scope` 保留。
- 分类结果由非矩阵 job 的输出传递：矩阵 job 的各 leg 共用同一个 output 键，下游可能读到空值。
- `streaming` job 自建 release 扩展（流式场景有阶段时限，debug 库会超时），在导入项目前把它放进编辑器实际读取的 `bin/debug` 槽位，再阻塞执行 `bash tools/ui_check.sh --streaming`（单步上限 10 分钟）。优化库只在探针 job 内使用，不混入 debug 导出产物。
- [流式场景](<../godot-project/test/streaming_check.tscn>) 使用独立用户数据目录，覆盖流式加载、编辑后卸载回读和重启读档等流程。`--world` 仍是独立的建档 / 读档槽位探针，不由此门禁执行。这些 headless 检查不替代真机 GPU、触屏或真实网络验证。

Android 腿还要：装 ADB、JDK 17、Android SDK（`platform-tools`、`platforms;android-35`、`build-tools;35.0.1`、`cmake;3.10.2.4988404`、`ndk;28.1.13356709`）、建 debug keystore、写 `editor_settings-4.7.tres` 的 SDK 路径、临时 patch `export_presets.cfg` 打开 arm64-v8a + armeabi-v7a；导出用 `--install-android-build-template --export-debug`。

> Godot 直接装在 runner 上（不再使用 godot-ci 容器），`godot` 命令由 action 加入 PATH；
> 导出模板安装到 `~/.local/share/godot/export_templates/4.7.2.stable/`。

## 5. 发布（.github/workflows/release.yml）

### 触发

- 推送形如 `v0.1.0` 的 tag；或
- 手动 `workflow_dispatch`，填写 `tag` 输入。

### 构建矩阵（每个平台一个 leg）

| name | Rust target | Godot 预设 | 产物 | experimental |
| --- | --- | --- | --- | --- |
| `linux-x86_64` | `x86_64-unknown-linux-gnu` | `Linux x86_64` | `build/linux/game.x86_64` | 否 |
| `linux-arm64` | `aarch64-unknown-linux-gnu`（cross） | `Linux arm64` | `build/linux/game.arm64` | 否 |
| `windows-x86_64` | `x86_64-pc-windows-gnu`（MinGW） | `Windows Desktop x64` | `build/windows/game.exe` | 否 |
| `android-apk` | `aarch64-linux-android` + `armv7-linux-androideabi` | `Android arm64` | `build/android/game.apk`（export_format 0） | 否 |
| `android-aab` | 同上 | `Android arm64` | `build/android/game.aab`（export_format 1） | 否 |

每个 leg 的步骤：

1. 安装 Rust target（Android 额外装 NDK `r28b` + `cargo-ndk`，用于交叉编译扩展）
2. **构建宿主动态库**（`bash ./build.sh`，Linux x86_64 debug）——Godot 编辑器导入场景时会实例化原生类 `BevyAppManager`，缺宿主库会导致导入/导出失败
3. 构建目标平台 release 动态库
4. Android 专属：装 JDK 17 + Android SDK（`platform-tools`、`platforms;android-35`、`build-tools;35.0.1`、`cmake;3.10.2.4988404`、`ndk;28.1.13356709`，与 Godot 4.7.2 的 `app/config.gradle` 对齐）+ debug keystore
   → 解码 release keystore → 写签名配置 → `--install-android-build-template`
5. 用 `godot --headless` 执行 `--import` + `--export-release "<preset>"`（Android 先 `--install-android-build-template`）
6. 上传 `build/`

### 汇总

`release` job 下载全部 artifact → 每个平台打一个 zip → `softprops/action-gh-release` 发布。

`continue-on-error: ${{ matrix.experimental }}`：当前所有平台（含 Android）都是 `false`，任一 leg 失败都会阻断发布；若以后新增实验平台，把它标成 `true` 即可恢复「失败不阻断」。

## 6. Android release 签名（必填 Secrets）

Android 预设开启了 `gradle_build/use_gradle_build=true` 且 `package/signed=true`，发布 APK 需要 release keystore。

在 `Settings → Secrets and variables → Actions` 添加：

| Secret | 值 |
| --- | --- |
| `ANDROID_KEYSTORE_BASE64` | keystore 文件的单行 base64 |
| `ANDROID_KEYSTORE_ALIAS` | key alias（Godot 的 `keystore/release_user`） |
| `ANDROID_KEYSTORE_PASSWORD` | store / key 密码 |

生成 base64：

```bash
base64 -w 0 release.keystore        # Linux
base64 -i release.keystore          # macOS
```

生成 keystore（若还没有）：

```bash
keytool -genkeypair -v -keystore release.keystore \
  -alias mykey -keyalg RSA -keysize 2048 -validity 10000
```

### 推荐：用 GitHub Actions 生成（无需本地 keytool）

仓库内置一次性工作流 `.github/workflows/generate-android-keystore.yml`：

1. GitHub → **Actions** → **Generate Android release keystore** → **Run workflow**；
   可填 `alias`（默认 `release`）、`password`（留空则自动生成随机强密码）、`validity_days`。
2. 证书主体直接使用 GitHub 上下文：`CN=<github.actor>, OU=<owner/repo>, O=<owner>, L=GitHub, ST=GitHub, C=US`。
3. 结果发布方式：
   - 若已配置 **`GH_PAT`**（有 `Secrets: Read and write` 权限的细粒度 PAT），工作流**自动写入**其余 3 个 Secrets（推荐）；
   - 否则（**仅私有仓库**）把 3 个值打印到该 run 的 **Summary** 供手动复制；公开仓库会直接拒绝，避免私钥外泄。
4. 生成的 keystore 作为 artifact `android-release-keystore` 保留 1 天，作为备份。

> ⚠️ 生成后请删除该 workflow run（含 Summary）与 artifact；keystore 与密码务必离线多处备份。

CI 中由 `.github/scripts/configure_android_keystore.py` 在导出前把下列字段写入
`godot-project/export_presets.cfg` 的 Android 预设（按预设 **名字** 定位，不依赖固定的 `preset.N`）：

```ini
keystore/release="/home/runner/work/<repo>/<repo>/.android-keystore/release.keystore"
keystore/release_user="<alias>"
keystore/release_password="<password>"
```

> 路径是 runner 上的**绝对路径**（CI 用 `${{ github.workspace }}/.android-keystore/release.keystore`），
> keystore 放在仓库根的 `.android-keystore/`（已 gitignore）。缺 secret 时该 leg 会在校验处失败；Android 已转强门禁，因此会阻断发布。

## 7. 本地复现

```bash
# debug：构建 + 导出（Linux）
bash ./build.sh
godot --headless --path godot-project --import
godot --headless --path godot-project --export-debug "Linux x86_64" build/linux/game.x86_64

# release 某平台（示例：Linux x86_64）
bash ./build.sh --release --target x86_64-unknown-linux-gnu
godot --headless --path godot-project --import
godot --headless --path godot-project --export-release "Linux x86_64" build/linux/game.x86_64

# 手动配置 Android 签名（本地）
mkdir -p .android-keystore && cp release.keystore .android-keystore/
ANDROID_KEYSTORE_PATH="$PWD/.android-keystore/release.keystore" \
ANDROID_KEYSTORE_ALIAS=mykey \
ANDROID_KEYSTORE_PASSWORD=*** \
python3 .github/scripts/configure_android_keystore.py
```

> 本地复现需先自行安装 Godot 4.7.2 与对应导出模板；keystore 路径用仓库内的绝对路径即可。

本地静态核查（不触发 Cargo/Godot/构建脚本）：

```bash
python3 .github/scripts/ci_scope.py --self-test
python3 tools/support_matrix_check.py
```

自测覆盖中文文档路径、代码移入 `docs/` 的重命名删除侧、共享依赖映射与空变更回退；`support_matrix_check.py` 同时校验 `scope` 检查名、`ci/*` 触发条件与两个工作流脚本的静态契约。

Linux 附加检查（流式示例以 x86_64 为例，Godot 项目已导入）：

```bash
cargo test --locked -p game-core --test compiled_motion streamed::streamed_owner_turns_locally_and_walks_and_jumps_on_authority -- --exact --nocapture
# game-core 不再定义 Cargo Feature；物理与网络固定编入，网络测试随默认 workspace 测试执行。
cargo test --locked --no-fail-fast --workspace --exclude godot-client-ext

bash ./build.sh --release --target x86_64-unknown-linux-gnu
mkdir -p godot-project/bin/debug
# 此步覆盖本地 debug 槽位；需要恢复时重新执行 bash ./build.sh。
cp godot-project/bin/release/libgodot_client_ext_linux_x86_64.so \
   godot-project/bin/debug/libgodot_client_ext_linux_x86_64.so
bash tools/ui_check.sh --streaming
```

## 8. 已知注意事项 / 待办

- **Android 构建/导出已跑稳**：发布矩阵里两个 Android leg 已改成 `experimental: false`（强门禁），失败会阻断发布；但 Android ARM64 JIT、可执行内存和真机规则回放仍是缺口（E17/5.2），见[支持矩阵](开发指南/支持矩阵.md)。
- **Windows 用 MinGW（`x86_64-pc-windows-gnu`）交叉编译**。若遇到加载兼容性问题，可改为
  `runs-on: windows-latest` + `x86_64-pc-windows-msvc`（`build.sh` 已支持该 triple）。
- **macOS 暂未纳入发布矩阵**；`.gdextension` 里保留了 macos 条目，导出预设暂缺；CI 的 macOS 仅跑 Rust 测试（排除 `godot-client-ext`）。
- **平台与配置支持范围**：见[支持矩阵](开发指南/支持矩阵.md)。Android 的 ARM64 JIT、真机规则回放和 ARMv7/`armeabi-v7a` 清理分别归 E17/5.2，当前不要按已支持处理。
- `setup-rust-toolchain@v1` 默认 `RUSTFLAGS=-D warnings`；CI 显式设为 `rustflags: ""`，由阻塞的 clippy 步骤显式拒绝 warning。
- Godot 版本升级时，同步修改各 workflow 的 `GODOT_VERSION` 与 `project.godot` 的 `config/features`。
- Android 导出不再依赖 godot-ci 镜像，改为 runner 上的 `actions/setup-java`（temurin 17）+ `android-actions/setup-android`（显式安装 android-35 / build-tools 35.0.1 / NDK 28.1.13356709）+ 自建 debug keystore。
  Godot 升级时这三个版本要跟着 `platform/android/java/app/config.gradle` 一起改。

## 9. 性能基准（.github/workflows/perf.yml）

性能工作流的路径过滤包含 Cargo/锁文件、`.cargo/**`、`rust-toolchain*`、`vendor/**` 等共享依赖，避免工具链或 vendor 补丁变化漏跑；`rule-matrix.yml` 同样覆盖共享依赖与 `crates/**`、`game-core/**`、`game-engine/**`。

`crates/voxel`、`game-engine`、`game-core` 用 criterion 写了 4 个 bench target：

| 包 | bench target | 内容 |
| --- | --- | --- |
| `voxel` | `mesh_rebuild` | mesh 重建 / 体素收集 / 增量更新 / 外部邻接 |
| `game-engine` | `voxel_rebuild` | 体素世界重建（需 `voxel` feature） |
| `game-engine` | `voxel_collider` | 碰撞几何构建：全体素 vs 外壳（需 `voxel,physics`） |
| `game-core` | `voxel_terrain` | LOD 划分 / 网格化 / 打包 |

### 为什么是「同机 A/B」而不是「对比入库基线」

托管 runner 的 CPU 型号、频率、邻居负载每次都不一样，跨机器的绝对耗时很容易差 20% 以上，
拿它直接当门禁只会刷出假警报。所以 perf job：

1. 用 `git worktree` 在基线 commit（PR 取 `base.sha`、push 取 `HEAD^`）上开一份干净检出；
2. 两侧各跑若干轮，**顺序对调**（基线→当前，当前→基线），抵消整机状态漂移；
3. 按轮次配对算 `Δ = 当前 / 基线 - 1`，取各轮 Δ 里最小的那个：
   **每一轮都变慢才算回归**（真实回归在顺序对调后依然存在，整机抖动不会）；
4. 超过 `.github/scripts/perf/thresholds.json` 的阈值 → job 失败，同时写 job summary
   并在 PR 上留言（fork 的 PR 只有只读 token，跳过留言）。

### 阈值

- 默认 15%。`wrap_block`、`external_occupancy/fast`、`terrain_pack`、
  `terrain_lod_partition` 这些微秒级基准单独放宽到 20–30%：纳秒/微秒级的测量受缓存与
  频率影响太大，收紧了只会误报。
- 报回归时先看报告的「波动」列：变异系数 > 10% 说明这一轮测得不稳。
  可以 `PERF_REPEAT=3` 重跑确认，再决定是改代码、还是调阈值。
- `single_edit/old_local_e2e` 是旧通道对照组，已列入 `ignore`。

### 指令数门禁（gungraun，job `instructions`）

墙钟 A/B 再稳也只是「相对时间」；真正在 CI 里不怕抖的是**指令数**。所以两条最贵的
热路径同时做了 gungraun 版本：

| 文件 | 覆盖 |
| --- | --- |
| `game-core/benches/terrain_inst.rs` | mesh+打包（LOD0/LOD3）、只打包、LOD 划分 |
| `game-engine/benches/voxel_collider_inst.rs` | 逐 chunk 收集实心体素、构建 parry Voxels |

gungraun 在 Valgrind Callgrind 下跑，统计执行了多少条指令，与 CPU 型号、频率、邻居负载
完全无关，所以**基线可以跨 runner 复用**，不用像墙钟那样同机 A/B：

- 基线目录 `.gungraun/`（已 gitignore），CI 用 `actions/cache`：`main` 上
  `--save-baseline=ci` 先比较再更新，PR 上 `--baseline=ci` 只读比较。
- 默认软阈值：`Ir` 涨幅 > 10% 退出码 3。要收紧/放松在 bench 的 `config` 里设
  `CallgrindMetrics`，或者直接用 CLI 的 `--callgrind-limits`。
- 局限：指令数**不反映缓存未命中/分配器行为**。它和墙钟 A/B 是互补关系，别只看一个。

本地跑（需要 valgrind + 独立的 runner，macOS/Windows 没有）：

```bash
sudo apt-get install -y valgrind
cargo install gungraun-runner --version 0.20.0 --locked   # 版本要和 Cargo.toml 的 gungraun 对齐
cargo bench -p game-core --bench terrain_inst -- --baseline=ci
cargo bench -p game-engine --features voxel,physics --bench voxel_collider_inst -- --baseline=ci
```

> instructions job 目前带 `continue-on-error: true`，先观察几次。
> 第一次在 CI 上跑通、数字稳定后，把 `.github/workflows/perf.yml` 里那一行删掉即可。

### 本地复现

```bash
# 完整 A/B（和 CI 一样的 2 轮）
bash .github/scripts/perf/ab.sh origin/main

# 只跑一个 bench、只跑 1 轮，快速看数字
PERF_ONLY=voxel_collider PERF_REPEAT=1 bash .github/scripts/perf/ab.sh origin/main

# 不看门禁，只跑出 criterion 报告
cargo bench -p game-core --bench voxel_terrain
```

产物在 `target/perf-out/`：`report.md`、`report.json`（每项的 mean / Δ / 波动）、
`base.log`、`head.log`。

> CI 用 `PERF_PROFILE=ci`：1s 预热 / 3s 采样 / 30 样本；本地想要更准可以
> `PERF_PROFILE=full`（criterion 默认的 3s 预热 / 5s 采样 / 100 样本）。

## 10. 故障排查

| 现象 | 可能原因 / 处理 |
| --- | --- |
| `Android build template not installed` | 导出前未执行 `--install-android-build-template`；见第 5/6 节 |
| Android release 签名失败 | 三个 secret 缺失或 alias/密码不匹配 |
| 导出时报找不到 `res://bin/...` | 动态库没有放到对应 profile 目录，或构建 target 与预设平台不一致 |
| 编辑器导入报 `BevyAppManager` 找不到 | 缺宿主平台（linux.debug.x86_64）动态库 |
| `Permission denied: ./build.sh` | 用 `bash ./build.sh`（CI 已如此调用） |
| 需要旧版 Godot | 扩展按 `api-4-2` 编译，可被 ≥4.2 的 Godot 加载；但 CI 导出固定用 4.7.2 |
