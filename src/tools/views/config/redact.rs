//! 配置视图里的密钥遮蔽。
//!
//! 凭据通常放在 `auth.json`；`[[mcp.servers]]` 与 `[[adapters]]` 的 `env` 也可为子进程
//! 提供 token。配置视图把这些值换成 [`REDACTED`]；整文件写回时，原样带回的占位符恢复
//! 成原值，模型不必也不能知道它们。

use toml_edit::{DocumentMut, Item, TableLike};

/// 被遮蔽的值在视图里显示成这个占位符。
pub(super) const REDACTED: &str = "<redacted>";

/// 分别处理两组进程；整文件写回的占位符不能在两组间错配。
#[derive(Clone, Copy)]
enum ProcessSection {
    Mcp,
    Adapters,
}

const PROCESS_SECTIONS: [ProcessSection; 2] = [ProcessSection::Mcp, ProcessSection::Adapters];

/// 遮蔽序列化后的有效配置（`/config/**` 视图）。
pub(super) fn redact_table(table: &mut toml::Table) {
    for section in PROCESS_SECTIONS {
        let processes = match section {
            ProcessSection::Mcp => table.get_mut("mcp").and_then(|mcp| mcp.get_mut("servers")),
            ProcessSection::Adapters => table.get_mut("adapters"),
        };
        let Some(processes) = processes.and_then(toml::Value::as_array_mut) else {
            continue;
        };
        for process in processes {
            if let Some(env) = process.get_mut("env").and_then(toml::Value::as_table_mut) {
                // 只遮蔽值；模型可以知道进程配了哪些变量，但不能读取其中的 token。
                for (_, value) in env.iter_mut() {
                    *value = toml::Value::String(REDACTED.to_owned());
                }
            }
        }
    }
}

/// 遮蔽 `sbot.toml` 原文（`/config.toml` 视图），其余内容与注释保持原样。
///
/// 原文解析失败时返回错误而不是原文：解析不了就无法确认里面没有密钥。
pub(super) fn redact_document(text: &str) -> Result<String, toml_edit::TomlError> {
    let mut document: DocumentMut = text.parse()?;
    for section in PROCESS_SECTIONS {
        for env in env_tables_mut(&mut document, section) {
            for (_, item) in env.iter_mut() {
                *item = toml_edit::value(REDACTED);
            }
        }
    }
    Ok(document.to_string())
}

/// 整文件写回前：新文档里仍是 [`REDACTED`] 的 env 值换回旧文档的原值。
///
/// 两边按分节、进程出现顺序与键名对应；随后的只读键检查会拒绝两组配置的任何实质变动。
pub(super) fn restore_redacted(new: &mut DocumentMut, old: &DocumentMut) {
    // 取旧文档的 env 表要可变借用，复制一份，避免改到调用方的旧文档。
    let mut old = old.clone();
    for section in PROCESS_SECTIONS {
        let old_envs = env_tables_mut(&mut old, section);
        for (new_env, old_env) in env_tables_mut(new, section).into_iter().zip(old_envs) {
            for (key, item) in new_env.iter_mut() {
                if item.as_str() == Some(REDACTED)
                    && let Some(original) = old_env.get(key.get())
                {
                    *item = original.clone();
                }
            }
        }
    }
}

/// 同一节的 `env` 表按出现顺序；表数组与内联数组都可以装进程配置。
fn env_tables_mut(document: &mut DocumentMut, section: ProcessSection) -> Vec<&mut dyn TableLike> {
    let processes = match section {
        ProcessSection::Mcp => document
            .get_mut("mcp")
            .and_then(|mcp| mcp.get_mut("servers")),
        ProcessSection::Adapters => document.get_mut("adapters"),
    };
    let processes: Vec<&mut dyn TableLike> = match processes {
        Some(Item::ArrayOfTables(array)) => array
            .iter_mut()
            .map(|process| process as &mut dyn TableLike)
            .collect(),
        Some(Item::Value(toml_edit::Value::Array(array))) => array
            .iter_mut()
            .filter_map(|process| {
                process
                    .as_inline_table_mut()
                    .map(|process| process as &mut dyn TableLike)
            })
            .collect(),
        _ => Vec::new(),
    };
    processes
        .into_iter()
        .filter_map(|process| process.get_mut("env").and_then(Item::as_table_like_mut))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "# keep me\n\
        [[mcp.servers]]\n\
        name = \"gh\"\n\
        command = \"npx\"\n\
        env = { GITHUB_TOKEN = \"s3cret\" }\n\
        \n\
        [[mcp.servers]]\n\
        name = \"db\"\n\
        command = \"db-mcp\"\n\
        [mcp.servers.env]\n\
        PASSWORD = \"hunter2\"\n";

    #[test]
    fn both_table_styles_are_redacted_and_comments_survive() {
        let redacted = redact_document(TEXT).unwrap();
        assert!(!redacted.contains("s3cret"), "{redacted}");
        assert!(!redacted.contains("hunter2"), "{redacted}");
        assert!(redacted.contains("GITHUB_TOKEN"), "{redacted}");
        assert!(redacted.contains("# keep me"), "{redacted}");

        // 内联数组写法同样遮蔽。
        let inline = redact_document(
            "[mcp]\nservers = [{ name = \"a\", command = \"b\", env = { K = \"v1\" } }]\n",
        )
        .unwrap();
        assert!(!inline.contains("v1"), "{inline}");
    }

    #[test]
    fn writing_back_the_redacted_text_restores_the_secrets() {
        let old: DocumentMut = TEXT.parse().unwrap();
        let mut new: DocumentMut = redact_document(TEXT).unwrap().parse().unwrap();
        restore_redacted(&mut new, &old);
        let restored: toml::Value = toml::from_str(&new.to_string()).unwrap();
        let original: toml::Value = toml::from_str(TEXT).unwrap();
        assert_eq!(restored, original);
    }

    #[test]
    fn adapter_env_is_redacted_and_restored_separately_from_mcp() {
        // 同名的环境变量在两种进程间不能串用；删掉一组也不能把占位符换成另一组的值。
        let text = format!(
            "{TEXT}\n[[adapters]]\nname = \"home\"\ncommand = \"python3\"\nenv = {{ GITHUB_TOKEN = \"adapter-secret\" }}\n"
        );
        for input in [
            text.as_str(),
            "adapters = [{ name = \"home\", command = \"python3\", env = { GITHUB_TOKEN = \"adapter-secret\" } }]\n",
        ] {
            let redacted = redact_document(input).unwrap();
            assert!(!redacted.contains("adapter-secret"), "{redacted}");
            let mut table: toml::Table = toml::from_str(input).unwrap();
            redact_table(&mut table);
            assert_eq!(
                table["adapters"][0]["env"]["GITHUB_TOKEN"].as_str(),
                Some(REDACTED)
            );
            let mut new = redacted.parse().unwrap();
            restore_redacted(&mut new, &input.parse().unwrap());
            assert_eq!(
                toml::from_str::<toml::Value>(&new.to_string()).unwrap(),
                toml::from_str::<toml::Value>(input).unwrap()
            );
        }
        let old: DocumentMut = text.parse().unwrap();
        let mut adapter_only: DocumentMut = "[[adapters]]\nname = \"home\"\ncommand = \"python3\"\nenv = { GITHUB_TOKEN = \"<redacted>\" }\n".parse().unwrap();
        restore_redacted(&mut adapter_only, &old);
        assert!(adapter_only.to_string().contains("adapter-secret"));
        assert!(!adapter_only.to_string().contains("s3cret"));
    }

    #[test]
    fn the_effective_config_table_is_redacted() {
        let mut table: toml::Table = toml::from_str(TEXT).unwrap();
        redact_table(&mut table);
        let text = toml::to_string(&table).unwrap();
        assert!(
            !text.contains("s3cret") && !text.contains("hunter2"),
            "{text}"
        );
    }
}
