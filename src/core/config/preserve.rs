//! 保留用户注释与键序的 TOML 原地改写（设计文档 3.5 / 红线 10）。

use super::watch::write_if_changed;
use super::*;

// ---------------------------------------------------------------------------
// 保留注释的序列化（红线 10：配置文件是给人看的）
//
// 思路：先把新配置序列化成一份「纯净文档」，再按字段粒度合并进现有文档的
// `toml_edit::DocumentMut` —— 只替换 `Item` 的值，`Key`/`Table` 上挂着的
// 注释（decor）、空行、键序全部原样保留；新增的段追加在末尾。
//
// 中间层为什么也用 toml_edit 而不是 toml::Value：`toml::map::Map` 是
// BTreeMap，过一道就会把 `[[services]]` 里的字段按字母序重排，
// 用户看到的顺序就和自己写的不一样了。
// ---------------------------------------------------------------------------

/// 允许在文档里「整体消失」的路径。
///
/// 只有表数组与纯表能缺席（解析时 `#[serde(default)]` 会补成空），
/// **标量数组不能**：`trusted_ips = []` 与「没有这个键」语义完全不同
/// （后者回到默认白名单，前者是真空白名单）。
const OMITTABLE_PATHS: &[&str] = &[
    "system",
    "system.mounts",
    "services",
    "services.inject_headers",
];

fn is_omittable(path: &str) -> bool {
    OMITTABLE_PATHS.contains(&path)
}

fn join_path(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_string()
    } else {
        format!("{prefix}.{key}")
    }
}

/// 值为空，且该路径允许缺席 → 文档里不该留下 `x = []` / `[x]` 这种噪声。
///
/// 另外还有一类「与默认值相同的标量」：写与不写解析结果完全一样，
/// 留在文档里只会让每次保存都多出一行（`follow_symlinks = true`），
/// 所以同样按可省略处理。**不等于默认值时必须写**，否则用户改的设置会丢。
fn is_omittable_item(path: &str, item: &toml_edit::Item) -> bool {
    if is_default_scalar(path, item) {
        return true;
    }
    if !is_omittable(path) {
        return false;
    }
    is_empty_item(item)
}

/// 该路径的标量值是否正好等于默认值（只有这类才能整条省略）。
fn is_default_scalar(path: &str, item: &toml_edit::Item) -> bool {
    match path {
        // `SystemConfig::default().follow_symlinks == true`
        "system.follow_symlinks" => {
            matches!(item, toml_edit::Item::Value(toml_edit::Value::Boolean(v)) if *v.value())
        }
        // `SystemConfig::default().media_symlink_scope == Local`
        "system.media_symlink_scope" => {
            matches!(item, toml_edit::Item::Value(toml_edit::Value::String(s)) if s.value() == "local")
        }
        _ => false,
    }
}

/// 插入新表前把「可省略的空键 / 默认值键」摘掉。
///
/// 不摘的话第一次保存会留下 `[system]/mounts = []`，第二次保存又把它当空段删掉，
/// 两次结果不一致（不幂等）。
fn prune_omittable(table: &mut toml_edit::Table, prefix: &str) {
    let drop_keys: Vec<String> = table
        .iter()
        .filter(|(key, item)| is_omittable_item(&join_path(prefix, key), item))
        .map(|(key, _)| key.to_string())
        .collect();
    for key in drop_keys {
        table.remove(&key);
    }
}

/// 这个 Item 在「写不写都一样」的意义上是不是空的。
fn is_empty_item(item: &toml_edit::Item) -> bool {
    match item {
        toml_edit::Item::Value(toml_edit::Value::Array(array)) => array.is_empty(),
        toml_edit::Item::ArrayOfTables(tables) => tables.is_empty(),
        toml_edit::Item::Table(table) => table.is_empty(),
        _ => false,
    }
}

/// 表里每一项都「可省略且为空」→ 整张表不必出现在文档里。
fn table_fully_omittable(path: &str, table: &toml_edit::Table) -> bool {
    !table.is_empty()
        && table
            .iter()
            .all(|(key, item)| is_omittable_item(&join_path(path, key), item))
}

/// 把数组摊成单行（`["a", "b"]`）。
///
/// 序列化产物里数组可能是 `[\n    "a",\n]` 的多行形式，直接 clone 会把用户
/// 原本单行的 `trusted_ips = [...]` 撑成好几行——值没变，格式却被改动了。
fn inline_array(array: &mut toml_edit::Array) {
    array.set_trailing_comma(false);
    array.set_trailing("");
    for (index, value) in array.iter_mut().enumerate() {
        value
            .decor_mut()
            .set_prefix(if index == 0 { "" } else { " " });
        value.decor_mut().set_suffix("");
    }
}

/// 递归摊平整份文档里的数组（含表内、表数组内）。
fn inline_all(table: &mut toml_edit::Table) {
    use toml_edit::{Item, Value};
    for (_, item) in table.iter_mut() {
        match item {
            Item::Value(Value::Array(array)) => inline_array(array),
            Item::Table(sub) => inline_all(sub),
            Item::ArrayOfTables(tables) => {
                for entry in tables.iter_mut() {
                    inline_all(entry);
                }
            }
            _ => {}
        }
    }
}

/// 把 `source` 合并进 `target`，返回「target 是否已变空」。
fn merge_table(target: &mut toml_edit::Table, source: &toml_edit::Table, prefix: &str) -> bool {
    use toml_edit::Item;

    // 1) 清掉「新配置里没有的键」与「应缺席的空键」。
    //    Config 是 deny_unknown_fields，所以前者只可能是用户从源码模式删掉的段。
    let drop_keys: Vec<String> = target
        .iter()
        .filter(|(key, _)| {
            let path = join_path(prefix, key);
            match source.get(key) {
                None => true,
                Some(item) => is_omittable_item(&path, item),
            }
        })
        .map(|(key, _)| key.to_string())
        .collect();
    for key in drop_keys {
        target.remove(&key);
    }

    // 2) 逐字段写入：已有表递归下去（保住表内的注释），缺的键补上。
    for (key, source_item) in source.iter() {
        let path = join_path(prefix, key);
        if is_omittable_item(&path, source_item) {
            continue;
        }

        if !target.contains_key(key) {
            // 整张表都是「可省略的空值」（如 `[system]` 下只有一个空 mounts）时
            // 不要写进文档：否则第一次保存留下 `[system]/mounts = []`，
            // 第二次保存又把它当空段删掉，两次结果不一致（不幂等）。
            if let Some(table) = source_item.as_table() {
                if table_fully_omittable(&path, table) {
                    continue;
                }
                let mut pruned = table.clone();
                prune_omittable(&mut pruned, &path);
                target.insert(key, toml_edit::Item::Table(pruned));
                continue;
            }
            target.insert(key, source_item.clone());
            continue;
        }

        // 注意：`get_mut` 的借用必须在下一次借用 `target` 前结束，
        // 所以「写值」与「合并后删空表」分成两步，不要塞进同一个 match 元组。
        match source_item {
            Item::Table(source_sub) => {
                let became_empty = match target.get_mut(key) {
                    Some(Item::Table(sub)) => merge_table(sub, source_sub, &path),
                    Some(slot) => {
                        *slot = source_item.clone();
                        false
                    }
                    None => false,
                };
                if became_empty {
                    target.remove(key);
                }
            }
            Item::ArrayOfTables(source_tables) => {
                if let Some(item) = target.get_mut(key) {
                    merge_table_array(item, source_tables, &path);
                }
            }
            _ => {
                if let Some(slot) = target.get_mut(key) {
                    *slot = source_item.clone();
                }
            }
        }
    }

    // 3) 递归合并后父表空了（例如只剩 `[system]` 而没挂载点），交给调用方删掉整段
    target.is_empty()
}

/// 表数组（`[[system.mounts]]` / `[[services]]`）的就地合并。
///
/// 按索引对齐：已有条目原地改字段（条目上的注释、条目内注释都保留），
/// 多出来的追加，少了的截断 —— 只有「条目数量变少」时才会丢掉被删条目的注释，
/// 那是用户真的删了它，可以接受。
fn merge_table_array(item: &mut toml_edit::Item, source: &toml_edit::ArrayOfTables, path: &str) {
    use toml_edit::Item;

    if !matches!(item, Item::ArrayOfTables(_)) {
        // 目标不是表数组（用户手写成了 `services = []`）→ 直接按新值重建
        *item = Item::ArrayOfTables(source.clone());
        return;
    }
    let Some(tables) = item.as_array_of_tables_mut() else {
        return;
    };
    for (index, entry) in source.iter().enumerate() {
        if index < tables.len() {
            if let Some(table) = tables.get_mut(index) {
                merge_table(table, entry, path);
            }
        } else {
            tables.push(entry.clone());
        }
    }
    while tables.len() > source.len() {
        let last = tables.len() - 1;
        tables.remove(last);
    }
}

/// 把配置渲染成文本，**保留 `existing` 里的注释**。
///
/// `existing` 为 `None`（首次保存）或解析失败时，退到带注释的默认模板 /
/// `to_string_pretty`：保存这个动作本身不该失败。
pub(super) fn render_preserving_comments(
    existing: Option<&str>,
    config: &Config,
) -> Result<String, String> {
    let plain = || toml::to_string_pretty(config).map_err(|e| format!("序列化配置失败: {e}"));

    let fresh = plain()?;
    let Ok(mut fresh_doc) = fresh.parse::<toml_edit::DocumentMut>() else {
        return plain();
    };
    inline_all(fresh_doc.as_table_mut());
    let Ok(mut doc) = existing
        .unwrap_or(DEFAULT_CONFIG_TOML)
        .parse::<toml_edit::DocumentMut>()
    else {
        // 现有文件被手改坏了（少括号之类）：退回全量重写，至少配置能保存成功
        return plain();
    };

    merge_table(doc.as_table_mut(), fresh_doc.as_table(), "");
    renumber_positions(&mut doc);
    relocate_mount_notes(&mut doc);
    Ok(doc.to_string())
}

/// 旧模板把 `[[system.mounts]]` 的说明写在文件最末尾。
///
/// 配置里一旦真有挂载点，这段说明就悬在最后一个段后面，跟它描述的
/// `[[system.mounts]]` 隔着 shares / terminal / media / log 好几段 ——
/// 用户看到的就是「挂载点段孤零零在前面，说明孤零零在后面」（v4.9.13）。
///
/// 保存时把它搬回挂载点段之前。只认**逐字匹配**的整块：用户把说明改过一个
/// 字，或者本来就没有挂载点段，都原样不动。
fn relocate_mount_notes(doc: &mut toml_edit::DocumentMut) {
    /// 与 `DEFAULT_CONFIG_TOML` 里的 system 段说明保持一致
    const BLOCK: &str = "\
# Mount points. `name` is optional: when omitted it is derived from the last
# path segment. Set it only when two mounts would otherwise look the same.
# Duplicate paths are rejected; nested mounts are allowed and warn on startup.
# [[system.mounts]]
# path = \"D:/Media\"
# readonly = false

# Follow symlinks that point outside a mount point. Traversal stays on the link
# path; writes never follow the final segment.
# [system]
# follow_symlinks = true

# Media library symlink policy: \"off\" ignores symlinks entirely; \"local\" follows
# only those whose target lives on a local filesystem, skipping rclone / NFS /
# SMB / sshfs mounts. Within one library a real file is indexed once: links
# pointing back into the library are skipped (the real location is scanned
# anyway); links to content outside the library are indexed at the link path.
# File manager browsing is unaffected and always follows `follow_symlinks` above.
# media_symlink_scope = \"local\"";

    let trailing = doc.trailing().as_str().unwrap_or_default().to_string();
    if !trailing.contains(BLOCK) {
        return;
    }
    // 没有挂载点段时不搬：这时它本来就在教用户「怎么加」
    let has_mounts = doc
        .as_table()
        .get("system")
        .and_then(toml_edit::Item::as_table)
        .and_then(|system| system.get("mounts"))
        .is_some_and(|item| item.as_array_of_tables().is_some_and(|a| !a.is_empty()));
    if !has_mounts {
        return;
    }

    let rest = trailing.replacen(BLOCK, "", 1);
    doc.set_trailing(rest.trim_end());

    let notes = BLOCK.to_string();
    let Some(mounts) = doc
        .as_table_mut()
        .get_mut("system")
        .and_then(toml_edit::Item::as_table_mut)
        .and_then(|system| system.get_mut("mounts"))
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .and_then(|tables| tables.get_mut(0))
    else {
        return;
    };
    // 条目原本可能带自己的行前注释，接在说明块后面，不能覆盖掉
    let own = mounts
        .decor()
        .prefix()
        .and_then(|prefix| prefix.as_str())
        .unwrap_or("")
        .to_string();
    mounts
        .decor_mut()
        .set_prefix(format!("\n{notes}\n\n{}", own.trim_start_matches('\n')));
}

/// 按「最终遍历顺序」重排每一张表在文档里的位置（v4.9.13）。
///
/// `Table::doc_position` 是**解析时按文本顺序**给的序号，`DocumentMut::fmt`
/// 用它做一次稳定排序来决定段落顺序。问题出在 merge：新表是从 `fresh`
/// 文档里 clone 过来的，**连它在 fresh 里的序号一起搬了进来**，于是新表带着
/// 「另一套编号」插进 existing。表现是段落跑到八竿子打不着的地方——
/// `[server.proxy]` 落到 `[auth]` 后面、`[auth.proxy_trust]` 落到 `[terminal]`
/// 后面，同一张父表的子段被拆得七零八落。
///
/// 这里按当前的 items 顺序（= 原文件顺序，新表 append 在父表末尾）重新编号，
/// 让排序依据只剩一个：先出现的先输出。用户手写的段序因此原样保留。
fn renumber_positions(doc: &mut toml_edit::DocumentMut) {
    let mut next = 0usize;
    renumber_table(doc.as_table_mut(), &mut next);
}

fn renumber_table(table: &mut toml_edit::Table, next: &mut usize) {
    if !table.is_dotted() {
        table.set_position(*next);
        *next += 1;
    }
    for (_, item) in table.iter_mut() {
        match item {
            toml_edit::Item::Table(sub) => renumber_table(sub, next),
            toml_edit::Item::ArrayOfTables(tables) => {
                for entry in tables.iter_mut() {
                    renumber_table(entry, next);
                }
            }
            _ => {}
        }
    }
}

impl Config {
    /// 原子写入配置文件（先写临时文件再 rename），**保留原有注释与键顺序**。
    ///
    /// 实现要点：不是 `toml::to_string_pretty` 全量重写（那会丢掉用户写的每一行注释，
    /// 破坏红线 10「配置文件可手改、注释可读」），而是把现有文件解析成
    /// `toml_edit::DocumentMut`，只在字段粒度上替换“值”，注释/空行/键序原地不动。
    ///
    /// 内容与现有文件一致时**不写盘**（设计文档 3.5）：既省一次 IO，
    /// 也避免自己触发一次无意义的热重载。
    pub async fn save_to(&self, path: &Path) -> Result<(), String> {
        self.validate()?;

        // 现有文件读不到（首次保存 / 权限问题）就用默认模板当骨架，
        // 这样生成出来的文件同样是带注释的版本，而不是一堆裸键值。
        let existing = tokio::fs::read_to_string(path).await.ok();
        let body = render_preserving_comments(existing.as_deref(), self)?;

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("创建配置目录 {} 失败: {e}", parent.display()))?;
        }

        write_if_changed(path, &body)
            .await
            .map_err(|e| format!("写入配置 {} 失败: {e}", path.display()))?;

        Ok(())
    }
}
