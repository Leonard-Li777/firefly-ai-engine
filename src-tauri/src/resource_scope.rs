// resource_scope.rs
// 资源查找范围约束（用户裁定 2026-10-14 统一契约，omni 侧 omni-geo/discover.rs 同构）：
//
// **主层（严格隔离，原有铁律不变）**：仅「自身安装目录」与「用户数据目录」。
// 禁止把自身主层的搜索根泄漏到 exe 目录之外；宿主 desktop 的共享 extraResources
// 不得凭 resource_dir 解析而成为安装根（防陈旧/错源 DLL 与模型被静默采纳）。
//
// **回退层（本次裁定新增）**：当主层白名单未命中时，按运行模式补两档宿主来源——
// - 仅开发模式：宿主 desktop 工程项目 `apps/desktop/build/extraResources/<子路径>`
//   （从 exe 目录与 cwd 逐级上溯 ≤6 级，命中含 apps/desktop 的工作区根）
// - 仅生产模式：宿主 desktop 共享资源目录的兄弟项 `<exe>/../<子路径>`、`<exe>/../../<子路径>`
//   （exe 部署在宿主 extraResources/bin/ 或 extraResources/bin/<tool>/ 之下）
//
// 模式判定：`cfg!(debug_assertions)`（cargo/tauri 开发态）或环境变量 `OMNI_DEV_MODE=1`
// （宿主 desktop spawn 时统一下发）。
//
// 历史说明：曾额外锚定编译期 `CARGO_MANIFEST_DIR/..`（引擎工程根）以覆盖开发态资源拓扑。
// 该锚点已移除——引擎统一由 desktop 部署到集成目录
// `apps/desktop/build/extraResources/bin/firefly-ai-engine/` 并以最终发布形态运行，
// 开发态资源由 `_up_/build/extraResources`（`cargo tauri dev`）或集成目录内的 1:1 镜像提供，
// 二者物理上都在 exe 目录之内。

use std::path::{Path, PathBuf};

/// 引擎用户数据目录基准名（生产环境保持原名以兼容存量数据与 NSIS 卸载脚本）
pub const APP_DATA_DIR_NAME: &str = "com.firefly.ai-engine";

/// 显式覆盖引擎数据目录的环境变量（供 E2E / 集成测试沙箱隔离）
pub const ENV_ENGINE_DATA_DIR: &str = "FIREFLY_ENGINE_DATA_DIR";

/// 宿主 desktop 统一下发的应用环境（production / development / canary）
pub const ENV_APP_ENV: &str = "APP_ENV";

/// 引擎开发态标记（与 lib.rs 日志级别复用）
pub const ENV_ENGINE_DEV: &str = "FIREFLY_ENGINE_DEV";

/// 宿主 desktop 透传的 worktree 分支名（非 main/master 时追加隔离后缀）
pub const ENV_WORKTREE_NAME: &str = "WORKTREE_NAME";

/// 宿主 desktop 统一下发的开发模式标记
pub const ENV_DEV_MODE: &str = "OMNI_DEV_MODE";

/// 是否为开发态：debug 构建，或宿主 desktop 显式标记
pub fn is_dev_mode() -> bool {
    if cfg!(debug_assertions) {
        return true;
    }
    std::env::var(ENV_DEV_MODE)
        .map(|v| v.trim() == "1")
        .unwrap_or(false)
}

/// 是否为标准 macOS 应用包内的 Resources 目录（Contents/MacOS → Contents/Resources）
fn is_macos_bundle_resources(exe_dir: &Path, candidate: &Path) -> bool {
    if !exe_dir.file_name().map(|n| n == "MacOS").unwrap_or(false) {
        return false;
    }
    if !candidate.file_name().map(|n| n == "Resources").unwrap_or(false) {
        return false;
    }
    match (exe_dir.parent(), candidate.parent()) {
        (Some(e), Some(c)) => e == c && e.file_name().map(|n| n == "Contents").unwrap_or(false),
        _ => false,
    }
}

/// 去掉 Windows `\\?\` 扩展前缀，便于同一目录的两种表示做包含判断
fn strip_extended_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(stripped) => PathBuf::from(stripped),
        None => path.to_path_buf(),
    }
}

/// 判断 resource_dir 是否属于本引擎自身安装树（位于 exe 目录之下）
/// 比较前去掉 `\\?\` 前缀；Windows 下忽略大小写（仅目录归属判定，不做分隔符转换）
fn is_under_exe_dir(resource_dir: &Path, exe_dir: &Path) -> bool {
    let res = strip_extended_prefix(resource_dir);
    let exe = strip_extended_prefix(exe_dir);
    if cfg!(windows) {
        let res_l = PathBuf::from(res.to_string_lossy().to_lowercase());
        let exe_l = PathBuf::from(exe.to_string_lossy().to_lowercase());
        res_l == exe_l || res_l.starts_with(&exe_l)
    } else {
        res == exe || res.starts_with(&exe)
    }
}

/// 计算允许的「自身安装目录」搜索根。
///
/// 规则：
/// 1. 以可执行文件所在目录为锚点，绝不向父级/祖先目录扩散
/// 2. macOS .app 包内标准 Contents/Resources（固定一步包内布局，非任意向上）
/// 3. Tauri resource_dir 仅当位于 exe 目录之下时才采纳；
///    否则（例如宿主 desktop 的共享 extraResources）一律丢弃。
///
/// 历史说明：曾额外锚定编译期 `CARGO_MANIFEST_DIR/..`（引擎工程根）以覆盖开发态资源拓扑。
/// 该锚点已移除——引擎统一由 desktop 部署到集成目录
/// `apps/desktop/build/extraResources/bin/firefly-ai-engine/` 并以最终发布形态运行，
/// 开发态资源由 `_up_/build/extraResources`（`cargo tauri dev`）或集成目录内的 1:1 镜像提供，
/// 二者物理上都在 exe 目录之内。
pub fn allowed_install_roots(resource_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();

    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let exe_dir = exe_dir.to_path_buf();
            push_unique(&mut roots, exe_dir.clone());

            // macOS 应用包标准资源目录（仅 .app/Contents/MacOS → .app/Contents/Resources）
            if let Some(contents) = exe_dir.parent() {
                let resources = contents.join("Resources");
                if is_macos_bundle_resources(&exe_dir, &resources) {
                    push_unique(&mut roots, resources);
                }
            }

            if let Some(res) = resource_dir {
                let accept = is_under_exe_dir(res, &exe_dir) || is_macos_bundle_resources(&exe_dir, res);
                if accept {
                    push_unique(&mut roots, res.to_path_buf());
                }
            }
        }
    }

    roots
}

/// 安装目录下 bin 子路径（收敛后单层确定性相对目录，消除 5 种 `_up_` 排列探测）：
/// - `extraResources/bin`：Tauri `{"../build/extraResources/": "extraResources/"}` 确定性映射根
/// - `build/extraResources/bin`：desktop 集成目录 1:1 镜像与本地 dev 目录
/// - `bin`：独立扁平布局兜底
fn install_bin_subpaths(root: &Path) -> Vec<PathBuf> {
    vec![
        root.join("extraResources").join("bin"),
        root.join("build").join("extraResources").join("bin"),
        root.join("bin"),
    ]
}

/// 允许的安装目录 bin 搜索目录列表
///
/// 主层为严格隔离白名单（`allowed_install_roots` × `install_bin_subpaths`）；
/// 末位追加回退层 `host_fallback_dirs(&["bin"])`（用户裁定 2026-10-14 统一契约：
/// 开发态宿主工程目录 / 生产态宿主共享兄弟目录）。
pub fn allowed_install_bin_dirs(resource_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for root in allowed_install_roots(resource_dir) {
        for bin in install_bin_subpaths(&root) {
            push_unique(&mut dirs, bin);
        }
    }
    // 回退层：主层未命中时才应走到这里（调用方按序探测，先到先得）
    for dir in host_fallback_dirs(&["bin"]) {
        push_unique(&mut dirs, dir);
    }
    dirs
}

/// 安装目录下模型元数据子路径（收敛后单层确定性相对目录，model_*.json 权威落点）：
/// - `extraResources/model`：Tauri `{"../build/extraResources/": "extraResources/"}` 确定性映射根
/// - `build/extraResources/model`：engine / integrated 工程内 generate:dims 产物
/// - `model`：独立打包扁平布局兜底
fn install_model_meta_subpaths(root: &Path) -> Vec<PathBuf> {
    vec![
        root.join("extraResources").join("model"),
        root.join("build").join("extraResources").join("model"),
        root.join("model"),
    ]
}

/// 允许的安装目录模型元数据搜索目录列表（与 bin 同一安装根白名单）
pub fn allowed_install_model_meta_dirs(resource_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for root in allowed_install_roots(resource_dir) {
        for dir in install_model_meta_subpaths(&root) {
            push_unique(&mut dirs, dir);
        }
    }
    // 回退层：主层未命中时才应走到这里（调用方按序探测，先到先得）
    for dir in host_fallback_dirs(&["model"]) {
        push_unique(&mut dirs, dir);
    }
    dirs
}

/// 开发态：从给定起点逐级上溯（≤6 级），收集宿主 `apps/desktop/build/extraResources/<子路径>`
fn dev_workspace_host_dirs(base: &Path, subpath: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut cur = base.to_path_buf();
    for _ in 0..6 {
        let mut p = cur.join("apps").join("desktop").join("build").join("extraResources");
        for s in subpath {
            p = p.join(s);
        }
        push_unique(&mut out, p);
        if !cur.pop() {
            break;
        }
    }
    out
}

/// 生产态：从给定起点上溯 1/2 级的兄弟资源目录 `<base>/../<子路径>`、`<base>/../../<子路径>`
/// （exe 部署在宿主 `extraResources/bin/` 或 `extraResources/bin/<tool>/` 之下，两者各覆盖一档）
fn prod_sibling_host_dirs(base: &Path, subpath: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for up in 1..=2usize {
        let mut p = base.to_path_buf();
        for _ in 0..up {
            p.pop();
        }
        for s in subpath {
            p = p.join(s);
        }
        push_unique(&mut out, p);
    }
    out
}

/// **回退层**（用户裁定 2026-10-14 统一契约）：宿主 desktop 来源的 `<子路径>` 目录。
///
/// - 仅开发模式：工作区内逐级上溯，取 `apps/desktop/build/extraResources/<子路径>`
/// - 仅生产模式：exe 兄弟 `../<子路径>` 与 `../../<子路径>`
///
/// 注意：该层**有意**越出 exe 目录（宿主集成部署的物理事实），仅作主层白名单的末位回退；
/// 主层（`allowed_install_roots` 系列）的严格隔离语义不变——宿主共享资源根仍然
/// 不得凭 `resource_dir` 解析成为安装根。
pub fn host_fallback_dirs(subpath: &[&str]) -> Vec<PathBuf> {
    let mut out = Vec::new();

    // 探测起点：exe 目录与 cwd（桌面 spawn 时 cwd=binDir，二者一致也无妨）
    let mut bases: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            bases.push(dir.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        bases.push(cwd);
    }

    for base in &bases {
        if is_dev_mode() {
            for dir in dev_workspace_host_dirs(base, subpath) {
                push_unique(&mut out, dir);
            }
        } else {
            for dir in prod_sibling_host_dirs(base, subpath) {
                push_unique(&mut out, dir);
            }
        }
    }

    out
}

/// worktree 分支名清洗后的最大长度（防 Windows MAX_PATH 260 字符溢出）
const MAX_WORKTREE_SEGMENT_LEN: usize = 48;

/// 清洗 worktree 分支名段，与 Desktop `worktree-env.ts` 的 `sanitizeName` 保持同构：
/// 转小写、非 `[a-z0-9_-]` 替换为 `-` 并折叠连续 `-`、裁剪首尾 `-`/`_`、截断至 48 字符；
/// 空值及主分支（main / master）返回 None，不追加后缀。
fn sanitize_worktree_segment(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "main" || lower == "master" {
        return None;
    }
    let mut sanitized = String::with_capacity(trimmed.len().min(MAX_WORKTREE_SEGMENT_LEN));
    let mut prev_dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            sanitized.push(ch);
            prev_dash = false;
        } else if ch == '-' {
            if !prev_dash {
                sanitized.push('-');
                prev_dash = true;
            }
        } else if !prev_dash {
            sanitized.push('-');
            prev_dash = true;
        }
    }
    let trimmed_seg = sanitized.trim_matches(|c| c == '-' || c == '_');
    let truncated = if trimmed_seg.len() > MAX_WORKTREE_SEGMENT_LEN {
        trimmed_seg[..MAX_WORKTREE_SEGMENT_LEN].trim_matches(|c| c == '-' || c == '_')
    } else {
        trimmed_seg
    };
    if truncated.is_empty() || truncated == "main" || truncated == "master" {
        return None;
    }
    Some(truncated.to_string())
}

/// 纯函数：按 Desktop `worktree-env.ts` 同构策略解析引擎数据目录名：
/// - 生产环境（`APP_ENV` 含 `prod`，或无 `APP_ENV` 且非开发态）：
///   `com.firefly.ai-engine`（显式非主分支 `WORKTREE_NAME` 时为 `com.firefly.ai-engine_<worktree>`）
/// - 灰度环境（`APP_ENV` 含 `can` / `gray`）：
///   `com.firefly.ai-engine_canary`（非主分支时追加 `_<worktree>`）
/// - 开发环境（`APP_ENV` 含 `dev`，或无 `APP_ENV` 且 `FIREFLY_ENGINE_DEV=1` / `OMNI_DEV_MODE=1` / `debug_assertions`）：
///   `com.firefly.ai-engine_development`（非主分支时追加 `_<worktree>`）
/// - 未知非空 `APP_ENV`（如 `staging`）：绝不静默回落生产目录，按清洗后的环境名独立隔离
pub fn resolve_engine_data_dir_name_with(
    app_env: Option<&str>,
    engine_dev: Option<&str>,
    omni_dev: Option<&str>,
    worktree_name: Option<&str>,
    is_debug: bool,
) -> String {
    let raw_env = app_env.map(|v| v.trim().to_ascii_lowercase()).unwrap_or_default();
    let is_dev_flag = engine_dev.map(|v| v.trim() == "1").unwrap_or(false)
        || omni_dev.map(|v| v.trim() == "1").unwrap_or(false)
        || is_debug;

    let normalized_env: String = if raw_env.is_empty() {
        if is_dev_flag {
            "development".to_string()
        } else {
            "production".to_string()
        }
    } else if raw_env.contains("prod") {
        "production".to_string()
    } else if raw_env.contains("can") || raw_env.contains("gray") {
        "canary".to_string()
    } else if raw_env.contains("dev") {
        "development".to_string()
    } else {
        sanitize_worktree_segment(Some(&raw_env)).unwrap_or_else(|| "development".to_string())
    };

    let wt = sanitize_worktree_segment(worktree_name);
    match (normalized_env.as_str(), wt) {
        ("production", None) => APP_DATA_DIR_NAME.to_string(),
        ("production", Some(wt_seg)) => format!("{APP_DATA_DIR_NAME}_{wt_seg}"),
        (env_name, None) => format!("{APP_DATA_DIR_NAME}_{env_name}"),
        (env_name, Some(wt_seg)) => format!("{APP_DATA_DIR_NAME}_{env_name}_{wt_seg}"),
    }
}

/// 纯函数：解析引擎用户数据目录根。
/// 若 `explicit_data_dir` 为非空绝对路径，优先采纳（忽略相对路径，防止随 cwd 漂移）。
pub fn resolve_user_data_root_with(
    explicit_data_dir: Option<&str>,
    base_data_dir: Option<PathBuf>,
    dir_name: &str,
) -> Option<PathBuf> {
    if let Some(raw) = explicit_data_dir {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if candidate.is_absolute() {
                return Some(candidate);
            }
        }
    }
    base_data_dir.map(|d| d.join(dir_name))
}

/// 按当前进程环境变量与编译模式解析引擎用户数据目录名
pub fn resolve_engine_data_dir_name() -> String {
    let app_env = std::env::var(ENV_APP_ENV).ok();
    let engine_dev = std::env::var(ENV_ENGINE_DEV).ok();
    let omni_dev = std::env::var(ENV_DEV_MODE).ok();
    let worktree_name = std::env::var(ENV_WORKTREE_NAME).ok();
    resolve_engine_data_dir_name_with(
        app_env.as_deref(),
        engine_dev.as_deref(),
        omni_dev.as_deref(),
        worktree_name.as_deref(),
        cfg!(debug_assertions),
    )
}

/// 用户数据目录根（支持绝对路径 `FIREFLY_ENGINE_DATA_DIR` 显式覆盖，否则按环境隔离为
/// `%APPDATA%/com.firefly.ai-engine` 或 `%APPDATA%/com.firefly.ai-engine_development` 等）
pub fn user_data_root() -> Option<PathBuf> {
    let explicit = std::env::var(ENV_ENGINE_DATA_DIR).ok();
    let dir_name = resolve_engine_data_dir_name();
    resolve_user_data_root_with(explicit.as_deref(), dirs::data_dir(), &dir_name)
}

/// 校验目标目录是否严格位于当前隔离环境的 `<user_data_root>/engines` 之下
/// （供删除引擎接口做归属保护，杜绝开发态误删生产目录或宿主安装目录中的引擎）
pub fn is_under_user_data_engines(target_dir: &Path) -> bool {
    let Some(root) = user_data_root() else {
        return false;
    };
    let engines_root = root.join("engines");
    let norm_engines = std::fs::canonicalize(&engines_root).unwrap_or(engines_root);
    let norm_target = std::fs::canonicalize(target_dir).unwrap_or_else(|_| target_dir.to_path_buf());
    // 禁止直接命中 engines 根目录本身，必须是其严格子目录
    path_dedup_key(&norm_target) != path_dedup_key(&norm_engines)
        && is_under_exe_dir(&norm_target, &norm_engines)
}

/// 允许的用户数据目录 bin 搜索目录列表
///
/// 仅限引擎自身命名空间 `com.firefly.ai-engine`。
/// 不再包含宿主 desktop 的 `%APPDATA%/firefly-ai-folder/bin`：
/// 该目录属宿主应用的用户数据，不属于「引擎自身安装目录 / 自身用户数据目录」两类白名单。
pub fn allowed_user_data_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(root) = user_data_root() {
        push_unique(&mut dirs, root.join("bin"));
        push_unique(&mut dirs, root.join("extraResources").join("bin"));
        push_unique(&mut dirs, root.join("engines"));
    }
    dirs
}

fn push_unique(list: &mut Vec<PathBuf>, path: PathBuf) {
    let key = path_dedup_key(&path);
    if list.iter().any(|p| path_dedup_key(p) == key) {
        return;
    }
    list.push(path);
}

/// 搜索根去重键：Windows 下忽略大小写与 `\\?\` 扩展前缀及末尾斜杠
/// （仅用于候选目录去重，不参与安全比较层的路径等价判定）
fn path_dedup_key(path: &Path) -> String {
    let mut s = path.to_string_lossy().into_owned();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        s = stripped.to_string();
    }
    while s.ends_with('\\') || s.ends_with('/') {
        s.pop();
    }
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_macos_bundle_resources_detection() {
        let exe_dir = Path::new("/Applications/Firefly AI Engine.app/Contents/MacOS");
        let res = Path::new("/Applications/Firefly AI Engine.app/Contents/Resources");
        assert!(is_macos_bundle_resources(exe_dir, res));

        let not_bundle = Path::new("/Applications/Other.app/Contents/Resources");
        assert!(!is_macos_bundle_resources(exe_dir, not_bundle));
    }

    #[test]
    fn test_reject_host_shared_resource_root() {
        // 模拟 sidecar：exe 在 .../extraResources/bin/firefly-ai-engine，
        // resource_dir 解析到宿主 desktop 的共享 .../extraResources
        let exe_dir = Path::new("D:/apps/desktop/build/extraResources/bin/firefly-ai-engine");
        let host_res = Path::new("D:/apps/desktop/build/extraResources");
        assert!(!is_under_exe_dir(host_res, exe_dir));
    }

    #[test]
    fn test_accept_resource_under_exe() {
        let exe_dir = Path::new("C:/Program Files/firefly-ai-engine");
        let res = Path::new("C:/Program Files/firefly-ai-engine/resources");
        assert!(is_under_exe_dir(res, exe_dir));
    }

    #[test]
    fn test_push_unique_dedups_win32_extended_prefix() {
        let mut list = Vec::new();
        push_unique(&mut list, PathBuf::from(r"D:\app\bin"));
        push_unique(&mut list, PathBuf::from(r"\\?\D:\app\bin"));
        push_unique(&mut list, PathBuf::from(r"d:\app\bin\"));
        assert_eq!(list.len(), 1, "应识别为同一搜索根");
    }

    #[test]
    fn test_install_roots_never_escape_exe_dir() {
        // 回归：不得再出现 CARGO_MANIFEST_DIR 之类的工程根锚点，
        // 所有安装根都必须落在 exe 目录之内。
        let exe_dir = std::env::current_exe()
            .expect("测试进程应有可执行路径")
            .parent()
            .expect("可执行文件应有父目录")
            .to_path_buf();

        let roots = allowed_install_roots(None);
        assert!(!roots.is_empty(), "至少应包含 exe 所在目录");
        for root in &roots {
            assert!(
                is_under_exe_dir(root, &exe_dir),
                "安装根越出 exe 目录: {root:?}（exe_dir={exe_dir:?}）"
            );
        }
    }

    #[test]
    fn test_host_shared_root_rejected_even_with_debug_build() {
        // 宿主 desktop 的共享 extraResources 一律不得成为安装根（debug 构建同样如此）
        let host_root = PathBuf::from("/repo/apps/desktop/build/extraResources");
        let roots = allowed_install_roots(Some(host_root.as_path()));
        assert!(
            !roots.contains(&host_root),
            "宿主共享资源根不得进入安装根: {roots:?}"
        );
    }

    #[test]
    fn test_integration_layout_maps_to_own_extra_resources() {
        // desktop 集成目录布局：exe 位于 .../extraResources/bin/firefly-ai-engine/
        // 引擎自身资源应解析到同级的 build/extraResources/bin，而不是宿主共享的 bin
        let exe_dir = Path::new("/repo/apps/desktop/build/extraResources/bin/firefly-ai-engine");
        let subpaths = install_bin_subpaths(exe_dir);

        assert!(
            subpaths.contains(&exe_dir.join("build").join("extraResources").join("bin")),
            "应包含集成目录内的 1:1 镜像资源路径"
        );
        assert!(
            !subpaths.contains(&PathBuf::from("/repo/apps/desktop/build/extraResources/bin")),
            "不得包含宿主共享 bin 目录"
        );
    }

    #[test]
    fn test_deterministic_extra_resources_layout() {
        // 收敛后不再包含 `_up_` 多重排列，统一收口到单层 `extraResources/bin` 与 `build/extraResources/bin`
        let exe_dir = Path::new("/repo/apps/firefly-ai-engine/src-tauri/target/debug");
        let subpaths = install_bin_subpaths(exe_dir);
        assert!(
            subpaths.contains(&exe_dir.join("extraResources").join("bin")),
            "应包含收敛后的确定性 extraResources/bin 路径"
        );
        assert!(
            !subpaths.iter().any(|p| p.to_string_lossy().contains("_up_")),
            "不应再包含 _up_ 归一化路径探测"
        );
    }

    #[test]
    fn test_user_data_dirs_only_engine_namespace() {
        // 用户数据白名单只应落在引擎自身命名空间下，不得指向宿主 desktop 的 firefly-ai-folder
        for dir in allowed_user_data_bin_dirs() {
            let s = dir.to_string_lossy().to_lowercase();
            assert!(
                !s.contains("firefly-ai-folder"),
                "用户数据白名单不得包含宿主 desktop 目录: {dir:?}"
            );
        }
    }

    #[test]
    fn test_host_fallback_dev_points_to_workspace_desktop() {
        // 开发态（cargo test 为 debug 构建）：从 <omni>/target/debug 上溯应命中工作区根的宿主工程目录
        let dirs = dev_workspace_host_dirs(Path::new("/repo/apps/omni/target/debug"), &["model"]);
        assert!(
            dirs.iter()
                .any(|d| d == Path::new("/repo/apps/desktop/build/extraResources/model")),
            "开发态回退层应含宿主 desktop 工程目录: {dirs:?}"
        );
    }

    #[test]
    fn test_host_fallback_prod_points_to_exe_siblings() {
        // 生产态：exe 在宿主 extraResources/bin/omni/ 下 ⇒ ../../<子路径> 命中 extraResources/<子路径>
        let dirs = prod_sibling_host_dirs(Path::new("/opt/app/extraResources/bin/omni"), &["model"]);
        assert!(
            dirs.iter()
                .any(|d| d == Path::new("/opt/app/extraResources/model")),
            "生产态回退层应含 exe 上两级兄弟目录: {dirs:?}"
        );
        // exe 直接在 extraResources/bin/ 下 ⇒ ../<子路径> 命中
        let dirs = prod_sibling_host_dirs(Path::new("/opt/app/extraResources/bin"), &["bin"]);
        assert!(
            dirs.iter().any(|d| d == Path::new("/opt/app/extraResources/bin")),
            "生产态回退层应含 exe 上一级兄弟目录: {dirs:?}"
        );
    }

    #[test]
    fn test_host_fallback_is_appended_after_primary_whitelist() {
        // 主层（严格隔离）必须排在回退层之前：宿主来源只作末位兜底
        let dirs = allowed_install_bin_dirs(None);
        if let Some(first_host) = dirs.iter().position(|d| d.to_string_lossy().contains("apps/desktop"))
        {
            assert!(first_host > 0, "宿主回退层必须排在主层之后: {dirs:?}");
            assert!(
                dirs[..first_host]
                    .iter()
                    .all(|d| !d.to_string_lossy().contains("apps/desktop")),
                "宿主回退层不得穿插在主层之间: {dirs:?}"
            );
        }
    }

    #[test]
    fn test_resolve_engine_data_dir_name_prod_and_dev_isolation() {
        // 生产环境（显式 APP_ENV=production 或 release 独立启动）保持裸目录名，兼容存量数据与 NSIS 卸载脚本
        assert_eq!(
            resolve_engine_data_dir_name_with(Some("production"), None, None, None, false),
            "com.firefly.ai-engine"
        );
        assert_eq!(
            resolve_engine_data_dir_name_with(None, None, None, None, false),
            "com.firefly.ai-engine"
        );
        // 显式 APP_ENV=production 优先于 FIREFLY_ENGINE_DEV=1 与 debug_assertions
        assert_eq!(
            resolve_engine_data_dir_name_with(Some("production"), Some("1"), Some("1"), Some("main"), true),
            "com.firefly.ai-engine"
        );

        // 开发环境（APP_ENV=development / FIREFLY_ENGINE_DEV=1 / OMNI_DEV_MODE=1 / debug 构建）
        assert_eq!(
            resolve_engine_data_dir_name_with(Some("development"), None, None, None, false),
            "com.firefly.ai-engine_development"
        );
        assert_eq!(
            resolve_engine_data_dir_name_with(None, Some("1"), None, None, false),
            "com.firefly.ai-engine_development"
        );
        assert_eq!(
            resolve_engine_data_dir_name_with(None, None, Some("1"), None, false),
            "com.firefly.ai-engine_development"
        );
        assert_eq!(
            resolve_engine_data_dir_name_with(None, None, None, None, true),
            "com.firefly.ai-engine_development"
        );

        // 灰度环境
        assert_eq!(
            resolve_engine_data_dir_name_with(Some("canary"), None, None, None, false),
            "com.firefly.ai-engine_canary"
        );
        assert_eq!(
            resolve_engine_data_dir_name_with(Some("gray"), None, None, None, false),
            "com.firefly.ai-engine_canary"
        );

        // 未知非空环境绝不静默回落生产目录
        assert_eq!(
            resolve_engine_data_dir_name_with(Some("staging"), None, None, None, false),
            "com.firefly.ai-engine_staging"
        );
    }

    #[test]
    fn test_resolve_engine_data_dir_name_worktree_and_sanitization() {
        // 主分支 main / master（含大小写混合）严禁追加后缀
        assert_eq!(
            resolve_engine_data_dir_name_with(Some("development"), None, None, Some("Main"), false),
            "com.firefly.ai-engine_development"
        );
        assert_eq!(
            resolve_engine_data_dir_name_with(Some("development"), None, None, Some("MASTER"), false),
            "com.firefly.ai-engine_development"
        );

        // 非主分支 worktree 追加隔离后缀，与 Desktop worktree-env.ts 同构（小写 + '-' 替换）
        assert_eq!(
            resolve_engine_data_dir_name_with(
                Some("development"),
                None,
                None,
                Some("Feat/Engine-Env-Isolation"),
                false
            ),
            "com.firefly.ai-engine_development_feat-engine-env-isolation"
        );
        assert_eq!(
            resolve_engine_data_dir_name_with(Some("production"), None, None, Some("exp-01"), false),
            "com.firefly.ai-engine_exp-01"
        );
        // 路径穿越、纯横线与超长分支名防护
        assert_eq!(
            resolve_engine_data_dir_name_with(Some("development"), None, None, Some("../../.."), false),
            "com.firefly.ai-engine_development"
        );
        assert_eq!(
            resolve_engine_data_dir_name_with(Some("development"), None, None, Some("---"), false),
            "com.firefly.ai-engine_development"
        );
        let long_branch = "feat/".to_string() + &"a".repeat(80);
        let resolved_long = resolve_engine_data_dir_name_with(
            Some("development"),
            None,
            None,
            Some(&long_branch),
            false,
        );
        let suffix = resolved_long
            .strip_prefix("com.firefly.ai-engine_development_")
            .expect("应保留截断后的 worktree 后缀");
        assert!(suffix.len() <= MAX_WORKTREE_SEGMENT_LEN);
    }

    #[test]
    fn test_resolve_user_data_root_explicit_override_and_relative_rejection() {
        let base = Some(PathBuf::from(if cfg!(windows) {
            r"C:\Users\tester\AppData\Roaming"
        } else {
            "/home/tester/.local/share"
        }));
        let abs_override = if cfg!(windows) {
            r"D:\sandbox\engine-data"
        } else {
            "/tmp/engine-data"
        };

        // 绝对路径显式覆盖生效
        assert_eq!(
            resolve_user_data_root_with(Some(abs_override), base.clone(), "com.firefly.ai-engine"),
            Some(PathBuf::from(abs_override))
        );
        // 相对路径与空白覆盖被拒绝，回落到默认隔离目录
        assert_eq!(
            resolve_user_data_root_with(Some("./relative-data"), base.clone(), "com.firefly.ai-engine_development"),
            base.as_ref().map(|b| b.join("com.firefly.ai-engine_development"))
        );
        assert_eq!(
            resolve_user_data_root_with(Some("   "), base.clone(), "com.firefly.ai-engine_development"),
            base.as_ref().map(|b| b.join("com.firefly.ai-engine_development"))
        );
    }
}
