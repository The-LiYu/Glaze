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

/// 由 Slint 原生 Markdown 渲染列表、强调、链接和行内代码；标题独立分段，
/// 因 StyledText 暂不支持标题本身。遇到不支持的 Markdown，保留原文而非丢失日志。
pub(crate) fn render(markdown: &str) -> Vec<crate::ChangelogBlock> {
    use slint::StyledText;

    fn push(blocks: &mut Vec<crate::ChangelogBlock>, text: &str, heading: bool) {
        let text = text.trim();
        if !text.is_empty() {
            blocks.push(crate::ChangelogBlock {
                heading,
                content: StyledText::from_markdown(text)
                    .unwrap_or_else(|_| StyledText::from_plain_text(text)),
            });
        }
    }

    let mut blocks = Vec::new();
    let mut body = String::new();
    let mut fence: Option<(char, usize)> = None;
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        // 代码围栏里的 # 不是标题。
        if let Some(marker @ ('`' | '~')) = trimmed.chars().next() {
            let count = trimmed.chars().take_while(|&c| c == marker).count();
            if count >= 3 {
                match fence {
                    None => fence = Some((marker, count)),
                    Some((open, size)) if marker == open && count >= size
                        && trimmed[count..].trim().is_empty() => fence = None,
                    _ => {}
                }
                body.push_str(line);
                body.push('\n');
                continue;
            }
        }
        let hashes = trimmed.bytes().take_while(|&c| c == b'#').count();
        if fence.is_none() && line.len() - trimmed.len() <= 3 && (1..=6).contains(&hashes)
            && trimmed[hashes..].starts_with(' ')
        {
            push(&mut blocks, &body, false);
            body.clear();
            push(&mut blocks, trimmed[hashes..].trim(), true);
        } else {
            // 顶层无序列表逐条渲染，布局间距作用到每条日志。
            // 缩进的子列表与续行仍跟随所属条目；有序列表保持整体编号语义。
            if fence.is_none() && ["- ", "* ", "+ "].iter().any(|marker| line.starts_with(marker)) {
                push(&mut blocks, &body, false);
                body.clear();
            }
            body.push_str(line);
            body.push('\n');
        }
    }
    push(&mut blocks, &body, false);
    blocks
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

    #[test]
    fn renders_current_notes_as_native_markdown() {
        let notes = current().unwrap();
        let blocks = render(&notes);
        assert!(!blocks.is_empty());
    }

    #[test]
    fn renders_headings_lists_and_inline_styles() {
        let blocks = render("### 新功能\n\n- **加粗** 和 `文件`\n- *强调*\n\n### 修复\n\n1. 第一项\n2. 第二项");
        assert_eq!(blocks.len(), 5);
        assert!(blocks[0].heading && blocks[3].heading);
        assert!(!blocks[1].heading && !blocks[2].heading && !blocks[4].heading);
        assert_eq!(blocks[1].content, slint::StyledText::from_markdown("- **加粗** 和 `文件`").unwrap());
    }

    #[test]
    fn separates_bullets_for_spacing_without_losing_subitems() {
        let source = "- 第一项\n  - 子项\n- 第二项";
        let blocks = render(source);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].content, slint::StyledText::from_markdown("- 第一项\n  - 子项").unwrap());
        assert_eq!(blocks[1].content, slint::StyledText::from_markdown("- 第二项").unwrap());
    }

    #[test]
    fn unsupported_syntax_is_not_lost() {
        let source = "```text\n# 不应成为标题\n```";
        let blocks = render(source);
        assert_eq!(blocks.len(), 1);
        assert!(!blocks[0].heading);
        assert_eq!(blocks[0].content, slint::StyledText::from_plain_text(source));
    }
}
