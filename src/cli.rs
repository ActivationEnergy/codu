use crate::models::ProviderKind;
use clap::Parser;
use std::path::PathBuf;

/// Inspect and clean local Codex, AGY, and Claude Code sessions and data directories.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "codu",
    version,
    about = "浏览本地会话，当前目录优先。使用 --source dsh 只读浏览 DeepSeek Harness。"
)]
pub struct Cli {
    /// 仅列出工作目录与此路径完全匹配的会话；省略则列出全部会话
    #[arg(value_name = "DIRECTORY")]
    pub directory: Option<PathBuf>,

    /// 输出完整 JSON（包含 source、size_bytes、path）
    #[arg(long, conflicts_with = "plain")]
    pub json: bool,

    /// 输出制表符分隔列表
    #[arg(long, conflicts_with = "json")]
    pub plain: bool,

    /// 选择来源，可重复。默认 codex、agy、claude，DSH 需显式选择
    #[arg(long, value_enum, value_name = "SOURCE")]
    pub source: Vec<ProviderKind>,

    /// 预填或过滤会话的搜索词（支持空格多词及 src:/status:/state:/del:/cwd: 限定词）
    #[arg(short = 'q', long, value_name = "QUERY")]
    pub query: Option<String>,

    /// 允许本地删除 Claude 单个会话文件或 AGY 孤儿目录，操作仍需确认
    #[arg(long)]
    pub allow_local_delete: bool,

    /// 在 stderr 输出各 Provider 的回退或告警信息
    #[arg(long)]
    pub verbose: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_parses_repeatable_source_and_allow_local_delete() {
        let parsed = Cli::try_parse_from([
            "codu",
            "--source",
            "agy",
            "--source",
            "codex",
            "--allow-local-delete",
            "--verbose",
            "/tmp",
        ])
        .expect("CLI arguments should parse");

        assert_eq!(parsed.source, vec![ProviderKind::Agy, ProviderKind::Codex]);
        assert_eq!(parsed.query, None);
        assert!(parsed.allow_local_delete);
        assert!(parsed.verbose);
        assert!(!parsed.json);
        assert!(!parsed.plain);
        assert_eq!(parsed.directory, Some(PathBuf::from("/tmp")));

        let defaults = Cli::try_parse_from(["codu"]).expect("empty args should parse");
        assert_eq!(defaults.directory, None);
        assert!(defaults.source.is_empty());
        assert_eq!(defaults.query, None);
        assert!(!defaults.allow_local_delete);
        assert!(!defaults.verbose);
        assert!(!defaults.json);
        assert!(!defaults.plain);

        let conflict = Cli::try_parse_from(["codu", "--json", "--plain"]);
        assert!(
            conflict.is_err(),
            "--json and --plain must be mutually exclusive"
        );
    }

    #[test]
    fn test_cli_parses_short_and_long_query() {
        let short = Cli::try_parse_from(["codu", "-q", "rust del:ok"]).expect("-q should parse");
        assert_eq!(short.query.as_deref(), Some("rust del:ok"));

        let long =
            Cli::try_parse_from(["codu", "--query", "src:agy"]).expect("--query should parse");
        assert_eq!(long.query.as_deref(), Some("src:agy"));

        let combined = Cli::try_parse_from(["codu", "--plain", "-q", "cwd:. status:idle"])
            .expect("combined flags should parse");
        assert!(combined.plain);
        assert_eq!(combined.query.as_deref(), Some("cwd:. status:idle"));
    }
}
