//! 更新日志：编译期内嵌仓库根目录的 `CHANGELOG.md`，按版本提取对应段落。

/// 仓库根目录的更新日志；修改后重新编译即可打进二进制
const CHANGELOG: &str = include_str!("../../CHANGELOG.md");

/// 从 Markdown 中取指定版本 `## vX.Y.Z` 标题下的正文
fn extract(doc: &str, version: &str) -> Option<String> {
    let want = version.trim().trim_start_matches(['v', 'V']);
    let mut found = false;
    let mut lines = Vec::new();
    for line in doc.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            if found {
                break;
            }
            let token = rest.split_whitespace().next().unwrap_or("");
            let token = token.trim_matches(|c| c == '[' || c == ']');
            if token.trim_start_matches(['v', 'V']).eq_ignore_ascii_case(want) {
                found = true;
            }
            continue;
        }
        if found {
            lines.push(line);
        }
    }
    let text = lines.join("\n").trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// 当前版本对应的更新日志
pub(crate) fn current() -> Option<String> {
    extract(CHANGELOG, env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "# 更新日志\n\n## v1.0.1\n\n- 修复 A\n- 修复 B\n\n## v1.0.0\n\n- 初始版本\n";

    #[test]
    fn extracts_matching_version_section() {
        assert_eq!(extract(SAMPLE, "1.0.1").as_deref(), Some("- 修复 A\n- 修复 B"));
        assert_eq!(extract(SAMPLE, "v1.0.0").as_deref(), Some("- 初始版本"));
    }

    #[test]
    fn returns_none_when_version_missing() {
        assert_eq!(extract(SAMPLE, "9.9.9"), None);
    }

    #[test]
    fn embedded_changelog_has_current_version() {
        assert!(current().is_some(), "CHANGELOG.md 缺少当前版本的更新日志");
    }
}
