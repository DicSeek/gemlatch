use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf, absolute};

use clap::ValueEnum;
use tempfile::NamedTempFile;

use crate::sandbox::strip_verbatim_prefix;

const CLAUDE_START: &str = "<!-- GEMLATCH_DELEGATION_RULE:START -->";
const CLAUDE_END: &str = "<!-- GEMLATCH_DELEGATION_RULE:END -->";
const CODEX_START: &str = "<!-- GEMLATCH_CODEX_RULE:START -->";
const CODEX_END: &str = "<!-- GEMLATCH_CODEX_RULE:END -->";
const SKILL_DIR_NAME: &str = "gemlatch-delegation";
const DISPATCH_SCRIPT: &str = if cfg!(windows) {
    "dispatch-delegate.ps1"
} else {
    "dispatch-delegate.sh"
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum RuleAgent {
    Antigravity,
    Claude,
    Cursor,
    Codex,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum RuleLanguage {
    Zh,
    En,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum RuleScope {
    Global,
    Project,
}

/// `hybrid` installs a short always-on routing rule plus the full on-demand skill. `always_on`
/// keeps the legacy full rule, and `skill` installs only the on-demand `SKILL.md`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum RuleMode {
    #[default]
    Hybrid,
    AlwaysOn,
    Skill,
}

#[derive(Debug)]
pub struct InstallRuleOptions {
    pub agent: RuleAgent,
    pub mention: String,
    pub lang: RuleLanguage,
    pub scope: Option<RuleScope>,
    pub mode: RuleMode,
    pub project_dir: Option<PathBuf>,
    pub dispatch_script: Option<PathBuf>,
    pub ui_mode: Option<String>,
    pub web_model: Option<String>,
    pub output: Option<PathBuf>,
    pub skill_output: Option<PathBuf>,
    pub dry_run: bool,
    pub force: bool,
}

struct InstallTargets {
    rule: Option<PathBuf>,
    skill: Option<PathBuf>,
    codex_config: Option<PathBuf>,
}

pub fn run_install_rule(opts: InstallRuleOptions) -> i32 {
    match install_rule(&opts, &mut io::stdout().lock()) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("gemlatch install-rule: {err}");
            1
        }
    }
}

fn install_rule(opts: &InstallRuleOptions, stdout: &mut impl Write) -> io::Result<()> {
    let targets = resolve_install_targets(opts)?;
    let script = match &opts.dispatch_script {
        Some(path) => absolute(path).map(strip_verbatim_prefix)?,
        None => {
            let exe = env::current_exe()?;
            let exe_dir = exe
                .parent()
                .ok_or_else(|| io::Error::other("executable has no parent directory"))?;
            let (path, found) = find_dispatch_script(exe_dir);
            if !found {
                eprintln!(
                    "gemlatch install-rule: warning: dispatch script was not found. Using {}. Pass --dispatch-script <path> to override.",
                    path.display()
                );
            }
            path
        }
    };
    if let Some(target) = &targets.rule {
        guard_runtime_credentials(target)?;
    }
    if let Some(target) = &targets.skill {
        guard_runtime_credentials(target)?;
    }
    if let Some(target) = &targets.codex_config {
        guard_runtime_credentials(target)?;
    }
    guard_runtime_credentials(&script)?;
    let rule = targets
        .rule
        .as_ref()
        .map(|_| render_rule(opts, &script))
        .transpose()?;
    let skill = targets
        .skill
        .as_ref()
        .map(|_| render_skill(opts, &script))
        .transpose()?;
    let codex_config = targets
        .codex_config
        .as_ref()
        .map(|target| {
            let existing = match fs::read_to_string(target) {
                Ok(text) => text,
                Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
                Err(err) => return Err(err),
            };
            let updated = update_codex_mcp_config(&existing)?;
            Ok::<_, io::Error>((updated, existing))
        })
        .transpose()?;
    if opts.dry_run {
        if let (Some(target), Some(rule)) = (&targets.rule, &rule) {
            write!(stdout, "Target: {}\n\n{rule}", target.display())?;
        }
        if let (Some(target), Some(skill)) = (&targets.skill, &skill) {
            write!(stdout, "\n\nSkill target: {}\n\n{skill}", target.display())?;
        }
        if let (Some(target), Some((updated, existing))) = (&targets.codex_config, &codex_config) {
            writeln!(
                stdout,
                "\n\nCodex MCP config target: {}\n",
                target.display()
            )?;
            if updated == existing {
                writeln!(
                    stdout,
                    "Existing GemLatch MCP configuration will be kept unchanged."
                )?;
            } else {
                // Only preview the generated block, never other servers or tokens.
                write!(stdout, "{}", codex_mcp_config_block())?;
            }
        }
        Ok(())
    } else {
        if let (Some(target), Some(rule)) = (&targets.rule, &rule) {
            write_rule(target, opts.agent, rule, opts.force).map_err(|err| {
                io::Error::new(err.kind(), format!("{}: {err}", target.display()))
            })?;
        }
        if let (Some(target), Some(skill)) = (&targets.skill, &skill) {
            write_standalone(target, skill, opts.force, "skill").map_err(|err| {
                io::Error::new(err.kind(), format!("{}: {err}", target.display()))
            })?;
        }
        if let (Some(target), Some((updated, existing))) = (&targets.codex_config, &codex_config)
            && *updated != *existing
        {
            write_atomic(target, updated).map_err(|err| {
                io::Error::new(err.kind(), format!("{}: {err}", target.display()))
            })?;
        }
        for (label, target) in [
            ("delegation rule", targets.rule.as_ref()),
            ("delegation skill", targets.skill.as_ref()),
        ] {
            if let Some(target) = target {
                writeln!(stdout, "Installed GemLatch {label} at {}", target.display())?;
            }
        }
        if let (Some(target), Some((updated, existing))) = (&targets.codex_config, &codex_config) {
            let action = if updated == existing {
                "Kept existing"
            } else {
                "Installed"
            };
            writeln!(
                stdout,
                "{action} GemLatch Codex MCP config at {}",
                target.display()
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
fn resolve_target(opts: &InstallRuleOptions) -> io::Result<PathBuf> {
    match opts.mode {
        RuleMode::Hybrid | RuleMode::AlwaysOn => resolve_rule_target(opts),
        RuleMode::Skill => resolve_skill_target(opts),
    }
}

fn resolve_install_targets(opts: &InstallRuleOptions) -> io::Result<InstallTargets> {
    let rule = match opts.mode {
        RuleMode::Hybrid | RuleMode::AlwaysOn => Some(resolve_rule_target(opts)?),
        RuleMode::Skill => None,
    };
    let skill = match opts.mode {
        RuleMode::Hybrid | RuleMode::Skill => Some(resolve_skill_target(opts)?),
        RuleMode::AlwaysOn => None,
    };
    let codex_config = if opts.agent == RuleAgent::Codex && opts.output.is_none() {
        Some(resolve_codex_config(opts)?)
    } else {
        None
    };
    Ok(InstallTargets {
        rule,
        skill,
        codex_config,
    })
}

fn resolve_rule_target(opts: &InstallRuleOptions) -> io::Result<PathBuf> {
    if let Some(path) = &opts.output {
        return absolute(path);
    }

    let scope = opts.scope.unwrap_or(match opts.agent {
        RuleAgent::Cursor => RuleScope::Project,
        RuleAgent::Antigravity | RuleAgent::Claude | RuleAgent::Codex => RuleScope::Global,
    });
    Ok(match scope {
        RuleScope::Global => match opts.agent {
            RuleAgent::Antigravity => home_dir()?
                .join(".gemini")
                .join("config")
                .join("rules")
                .join("gemlatch-delegation.md"),
            RuleAgent::Claude => home_dir()?.join(".claude").join("CLAUDE.md"),
            RuleAgent::Cursor => {
                return Err(io::Error::other(
                    "Cursor rules are project-scoped under .cursor/rules/. Use --scope project or pass --output <path>.",
                ));
            }
            RuleAgent::Codex => home_dir()?.join(".codex").join("AGENTS.md"),
        },
        RuleScope::Project => {
            let base = match &opts.project_dir {
                Some(path) => absolute(path)?,
                None => env::current_dir()?,
            };
            match opts.agent {
                RuleAgent::Antigravity => base
                    .join(".agents")
                    .join("rules")
                    .join("gemlatch-delegation.md"),
                RuleAgent::Claude => base.join("CLAUDE.md"),
                RuleAgent::Cursor => base
                    .join(".cursor")
                    .join("rules")
                    .join("gemlatch-delegation.mdc"),
                RuleAgent::Codex => base.join("AGENTS.md"),
            }
        }
    })
}

fn resolve_skill_target(opts: &InstallRuleOptions) -> io::Result<PathBuf> {
    if let Some(path) = &opts.skill_output {
        return absolute(path);
    }
    if opts.mode == RuleMode::Skill
        && let Some(path) = &opts.output
    {
        return absolute(path);
    }
    if opts.mode == RuleMode::Hybrid && opts.output.is_some() {
        return Err(io::Error::other(
            "hybrid mode with --output requires --skill-output <path> so both generated files have explicit destinations",
        ));
    }
    let scope = opts.scope.unwrap_or(match opts.agent {
        RuleAgent::Cursor => RuleScope::Project,
        RuleAgent::Antigravity | RuleAgent::Claude | RuleAgent::Codex => RuleScope::Global,
    });
    Ok(match scope {
        RuleScope::Global => match opts.agent {
            RuleAgent::Antigravity => home_dir()?
                .join(".gemini")
                .join("config")
                .join("skills")
                .join(SKILL_DIR_NAME)
                .join("SKILL.md"),
            RuleAgent::Claude => home_dir()?
                .join(".claude")
                .join("skills")
                .join(SKILL_DIR_NAME)
                .join("SKILL.md"),
            RuleAgent::Cursor | RuleAgent::Codex => home_dir()?
                .join(".agents")
                .join("skills")
                .join(SKILL_DIR_NAME)
                .join("SKILL.md"),
        },
        RuleScope::Project => {
            let base = match &opts.project_dir {
                Some(path) => absolute(path)?,
                None => env::current_dir()?,
            };
            match opts.agent {
                RuleAgent::Antigravity => base
                    .join(".agents")
                    .join("skills")
                    .join(SKILL_DIR_NAME)
                    .join("SKILL.md"),
                RuleAgent::Claude => base
                    .join(".claude")
                    .join("skills")
                    .join(SKILL_DIR_NAME)
                    .join("SKILL.md"),
                RuleAgent::Cursor => base
                    .join(".cursor")
                    .join("skills")
                    .join(SKILL_DIR_NAME)
                    .join("SKILL.md"),
                RuleAgent::Codex => base
                    .join(".agents")
                    .join("skills")
                    .join(SKILL_DIR_NAME)
                    .join("SKILL.md"),
            }
        }
    })
}

fn resolve_codex_config(opts: &InstallRuleOptions) -> io::Result<PathBuf> {
    let scope = opts.scope.unwrap_or(RuleScope::Global);
    Ok(match scope {
        RuleScope::Global => home_dir()?.join(".codex").join("config.toml"),
        RuleScope::Project => {
            let base = match &opts.project_dir {
                Some(path) => absolute(path)?,
                None => env::current_dir()?,
            };
            base.join(".codex").join("config.toml")
        }
    })
}

fn home_dir() -> io::Result<PathBuf> {
    let vars = if cfg!(windows) {
        ["USERPROFILE", "HOME"]
    } else {
        ["HOME", "USERPROFILE"]
    };
    let home = vars
        .into_iter()
        .filter_map(env::var_os)
        .find(|value| !value.is_empty())
        .ok_or_else(|| {
            io::Error::other(
                "home directory unavailable. Set HOME or USERPROFILE, or pass --output <path>.",
            )
        })?;
    absolute(home)
}

fn find_dispatch_script(exe_dir: &Path) -> (PathBuf, bool) {
    let local = exe_dir.join("examples").join(DISPATCH_SCRIPT);
    if local.is_file() {
        return (strip_verbatim_prefix(local), true);
    }
    if matches!(
        exe_dir.file_name().and_then(|n| n.to_str()),
        Some("debug" | "release")
    ) && let Some(root) = exe_dir.ancestors().nth(2)
    {
        let in_source_tree = root.join("examples").join(DISPATCH_SCRIPT);
        if in_source_tree.is_file() {
            return (strip_verbatim_prefix(in_source_tree), true);
        }
    }
    (strip_verbatim_prefix(local), false)
}

fn guard_runtime_credentials(path: &Path) -> io::Result<()> {
    fn reserved(path: &Path) -> bool {
        path.parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(".runtime"))
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    [
                        "secret.key",
                        "current-mcp-url.txt",
                        "lead.key",
                        "current-lead-mcp-url.txt",
                    ]
                    .iter()
                    .any(|reserved| name.eq_ignore_ascii_case(reserved))
                })
    }
    if reserved(path) || fs::canonicalize(path).is_ok_and(|path| reserved(&path)) {
        return Err(io::Error::other(
            "runtime credential files cannot be used as rule or dispatch script paths",
        ));
    }
    Ok(())
}

fn write_rule(target: &Path, agent: RuleAgent, rule: &str, force: bool) -> io::Result<()> {
    let existing = match fs::read(target) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let content = match (agent, existing.as_deref()) {
        (RuleAgent::Claude | RuleAgent::Codex, Some(bytes)) => {
            let text = std::str::from_utf8(bytes).map_err(io::Error::other)?;
            merge_marked_rule(text, rule, agent)?
        }
        (_, Some(bytes)) if bytes == rule.as_bytes() => return Ok(()),
        (_, Some(_)) if !force => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "an existing rule differs from the generated rule. Pass --force to overwrite it",
            ));
        }
        _ => rule.to_owned(),
    };
    if existing.as_deref() == Some(content.as_bytes()) {
        return Ok(());
    }

    let parent = target
        .parent()
        .ok_or_else(|| io::Error::other("rule path has no parent directory"))?;
    fs::create_dir_all(parent)?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    temporary.write_all(content.as_bytes())?;
    if existing.is_some() {
        temporary
            .as_file()
            .set_permissions(fs::metadata(target)?.permissions())?;
    }
    if existing.is_some() || (force && !matches!(agent, RuleAgent::Claude | RuleAgent::Codex)) {
        temporary.persist(target)?;
    } else {
        temporary.persist_noclobber(target)?;
    }
    Ok(())
}

fn write_standalone(target: &Path, content: &str, force: bool, label: &str) -> io::Result<()> {
    match fs::read(target) {
        Ok(existing) if existing == content.as_bytes() => return Ok(()),
        Ok(_) if !force => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "an existing {label} differs from the generated content. Pass --force to overwrite it"
                ),
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    write_atomic(target, content)
}

fn write_atomic(target: &Path, content: &str) -> io::Result<()> {
    let existing_permissions = fs::metadata(target)
        .ok()
        .map(|metadata| metadata.permissions());
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::other("target path has no parent directory"))?;
    fs::create_dir_all(parent)?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    temporary.write_all(content.as_bytes())?;
    if let Some(permissions) = existing_permissions {
        temporary.as_file().set_permissions(permissions)?;
    }
    temporary.persist(target).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
const CODEX_MCP_SECTION_HEADER: &str = "[mcp_servers.gemlatch]";

fn codex_mcp_config_block() -> &'static str {
    r#"[mcp_servers.gemlatch]
url = "http://127.0.0.1:3006/mcp"
bearer_token_env_var = "GEMLATCH_MCP_KEY"
enabled_tools = ["workspace_snapshot", "code_context", "batch_submit", "batch_status", "batch_wait"]
"#
}

fn update_codex_mcp_config(existing: &str) -> io::Result<String> {
    let parsed = toml::from_str::<toml::Value>(existing).map_err(|_| {
        // TOML's diagnostic can contain the entire line, including credentials.
        io::Error::other("existing Codex config is invalid TOML; no config was written")
    })?;
    if let Some(existing_server) = parsed
        .get("mcp_servers")
        .and_then(|servers| servers.get("gemlatch"))
    {
        if !existing_server.is_table() {
            return Err(io::Error::other(
                "existing mcp_servers.gemlatch must be a table; no config was written",
            ));
        }
        // Existing entries are user-owned, including the transport, an explicit
        // empty or restricted list, and the intentional absence of a list.
        return Ok(existing.to_owned());
    }

    let newline = if existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut updated = existing.to_owned();
    if !updated.is_empty() {
        if !updated.ends_with('\n') {
            updated.push_str(newline);
        }
        if !updated.ends_with(&format!("{newline}{newline}")) {
            updated.push_str(newline);
        }
    }
    updated.push_str(&codex_mcp_config_block().replace('\n', newline));
    toml::from_str::<toml::Value>(&updated).map_err(|_| {
        io::Error::other("cannot add a standalone GemLatch MCP table to the existing Codex config; no config was written")
    })?;
    Ok(updated)
}

fn merge_marked_rule(existing: &str, rule: &str, agent: RuleAgent) -> io::Result<String> {
    let (start_marker, end_marker) = match agent {
        RuleAgent::Claude => (CLAUDE_START, CLAUDE_END),
        RuleAgent::Codex => (CODEX_START, CODEX_END),
        _ => {
            return Err(io::Error::other(
                "marked rule merge is only supported for Claude and Codex",
            ));
        }
    };
    let crlf = existing.contains("\r\n");
    let newline = if crlf { "\r\n" } else { "\n" };
    let rendered = if crlf {
        rule.replace('\n', "\r\n")
    } else {
        rule.to_owned()
    };
    let block = rendered.trim_end_matches(['\r', '\n']);
    let mut starts = existing.match_indices(start_marker);
    let mut ends = existing.match_indices(end_marker);
    match (starts.next(), ends.next()) {
        (Some((start, _)), Some((end, _)))
            if start < end && starts.next().is_none() && ends.next().is_none() =>
        {
            Ok(format!(
                "{}{block}{}",
                &existing[..start],
                &existing[end + end_marker.len()..]
            ))
        }
        (None, None) => {
            let mut combined = existing.to_owned();
            if !existing.is_empty() {
                if !existing.ends_with('\n') {
                    combined.push_str(newline);
                }
                if !existing.ends_with("\n\n") && !existing.ends_with("\n\r\n") {
                    combined.push_str(newline);
                }
            }
            combined.push_str(&rendered);
            Ok(combined)
        }
        _ => Err(io::Error::other(
            "rule markers are incomplete, out of order, or repeated. Fix the markers before installing",
        )),
    }
}

fn unsafe_line_char(ch: char) -> bool {
    ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}')
}

fn validate_arg<'a>(option: &str, value: &'a str) -> io::Result<&'a str> {
    if value.chars().any(|ch| {
        unsafe_line_char(ch)
            || matches!(
                ch,
                '\'' | '"' | '‘' | '’' | '‚' | '‛' | '“' | '”' | '„' | '‟'
            )
    }) {
        return Err(io::Error::other(format!(
            "{option} must not contain control characters, line breaks, or quotes"
        )));
    }
    let value = value.trim();
    if value.is_empty() {
        return Err(io::Error::other(format!("{option} must not be empty")));
    }
    Ok(value)
}

fn shell_literal(value: &str) -> String {
    let quoted = if cfg!(windows) {
        let mut escaped = String::new();
        for ch in value.chars() {
            escaped.push(ch);
            if matches!(ch, '\'' | '‘' | '’' | '‚' | '‛') {
                escaped.push(ch);
            }
        }
        escaped
    } else {
        value.replace('\'', "'\\''")
    };
    format!("'{quoted}'")
}

fn render_rule(opts: &InstallRuleOptions, script: &Path) -> io::Result<String> {
    render_with_mode(opts, script, opts.mode, false)
}

fn render_skill(opts: &InstallRuleOptions, script: &Path) -> io::Result<String> {
    render_with_mode(opts, script, RuleMode::Skill, opts.mode == RuleMode::Hybrid)
}

fn render_with_mode(
    opts: &InstallRuleOptions,
    script: &Path,
    mode: RuleMode,
    hybrid_skill: bool,
) -> io::Result<String> {
    let script = script
        .to_str()
        .filter(|s| !s.chars().any(unsafe_line_char))
        .ok_or_else(|| io::Error::other("--dispatch-script must be a single-line UTF-8 path"))?;
    let mention = validate_arg("--mention", &opts.mention)?;
    let mention = validate_arg("--mention", mention.strip_prefix('@').unwrap_or(mention))?;
    let script = shell_literal(script);
    let mention = shell_literal(mention);
    let (recon, acceptance, review, continuation, mut dispatch) = if cfg!(windows) {
        (
            "-Template recon",
            "-Acceptance",
            "-CrossReview",
            "-Mode continue",
            format!(
                "& {script} -TaskFile $taskFile -TargetDir (Get-Location).Path -Mode new -Template build -Acceptance 'preset:cargo_check' -Mention {mention} -AutoSwitchWorkspace"
            ),
        )
    } else {
        (
            "--template recon",
            "--acceptance",
            "--cross-review",
            "--mode continue",
            format!(
                "bash {script} --task-file \"$task_file\" --target-dir \"$PWD\" --mode new --template build --acceptance 'preset:cargo_check' --mention {mention} --auto-switch-workspace"
            ),
        )
    };
    for (option, ps_flag, value) in [
        ("--ui-mode", "-UiMode", opts.ui_mode.as_deref()),
        ("--web-model", "-WebModel", opts.web_model.as_deref()),
    ] {
        if let Some(value) = value {
            let flag = if cfg!(windows) { ps_flag } else { option };
            dispatch.push_str(&format!(
                " {flag} {}",
                shell_literal(validate_arg(option, value)?)
            ));
        }
    }

    let (description, task_text) = match opts.lang {
        RuleLanguage::Zh => (
            "将多步工程任务委派给 Gemini Web，并在本地验收。",
            "按侦察结果实施指定变更。写明范围、约束和验收标准。",
        ),
        RuleLanguage::En => (
            "Delegate multi-step engineering tasks to Gemini Web and verify them locally.",
            "Implement the scoped change from recon. State the scope, constraints, and acceptance criteria.",
        ),
    };
    let snippet = if cfg!(windows) {
        format!(
            r#"```powershell
$taskFile = [IO.Path]::GetTempFileName()
try {{
    $taskText = @'
{task_text}
'@
    [IO.File]::WriteAllText($taskFile, $taskText)
    {dispatch}
    $dispatchExit = $LASTEXITCODE
}} finally {{
    Remove-Item -LiteralPath $taskFile
}}
exit $dispatchExit
```"#
        )
    } else {
        format!(
            r#"```bash
(
  task_file=$(mktemp) || exit
  trap 'rm -f -- "$task_file"' EXIT
  cat >"$task_file" <<'GEMLATCH_TASK' || exit
{task_text}
GEMLATCH_TASK
  {dispatch}
)
```"#
        )
    };
    let full_body = match opts.lang {
        RuleLanguage::Zh => format!(
            r#"# GemLatch 委派规则

## 任务分流

- `<= 2` 次工具调用可完成的任务和需要亲自做出的架构判断，由主 Agent 直接处理。
- `>= 3` 次工具调用的代码勘察、多文件修改或构建测试，委派给 Gemini Web。

## 两阶段委派

1. 用 `{recon}` 做只读侦察（0 次 Allow 弹窗），记录文件、行号和边界条件。
2. 用 `build` 模板提交聚焦的实现任务，以 `{acceptance}` 指定网关执行的本地验收命令。把修改合并到尽量少的 `safe_patch` 调用中。

## 单轮派发

在一次终端调用中写入 UTF-8 任务文件并调用派发脚本。等待脚本返回紧凑 JSON，禁止轮询。替换示例的任务正文和验收命令。侦察阶段使用 `{recon}` 并省略 `{acceptance}`。

{snippet}

## 分层验收与两轮熔断

1. 先看 `<= 3 KiB` 的 JSON，重点检查 `status`、`exit_code`、`changed_files`、`acceptance_passed`、`acceptance_summary`、`risk_points` 和 `review`。按需读取 `report_path` 中的完整报告。
2. 高风险变更启用 `{review}`，让第二个只读会话检查差异。
3. 同一子任务最多返工 2 轮。用 `{continuation}` 复用会话。第二轮仍未通过验收时停止委派，由主 Agent 接管收尾。

ego 收尾先核对原任务终态、页面回执和已保存的报告或补丁。只关闭明确属于本任务的自建页。保留用户页、用户接管页、仍在生成或验收的页，以及待续接的原对话。清理失败时记录任务 ID 和原因，避免按标签名批量关闭。

## 退出码与人工授权

| 退出码 | 状态 | 处理方式 |
| --- | --- | --- |
| `0` | `completed` | 进入分层验收 |
| `1` | `local_error` | 检查参数和本地前置条件 |
| `2` | `failed` | 查看 `summary`、`blockers` 和验收结果 |
| `3` | `needs_input` | 提请用户澄清或在当前会话补充条件 |
| `4` | `needs_human` | 请用户处理登录、验证码或 Allow/Deny 卡片 |
| `5` | `timed_out` | 缩小任务范围或调整超时 |
| `6` | `cancelled` | 确认任务已取消 |
| `7` | `completed_unreported` | 查看 `web_reply_excerpt` 并在当前会话追问 |
| **`10`** | **`gateway_unreachable`** | **立即停止（STOP），请用户启动启用委派的网关。禁止静默回退到主 Agent 并消耗其配额执行大型任务。** |
| `11` | `workspace_conflict` / `outside_gateway_root` | 检查网关工作区和运行中的任务 |
| `12` | `cdp_unavailable` | 检查 Chrome 调试端口和登录状态 |
| `13` | `gate_mismatch` | 核对 Gemini Web 界面模式和模型 |
| `14` | `review_rejected` | 根据审查意见返工 |
| `15` | `rate_limited` | 按 `retry_after_sec` 等待模型冷却后再试 |

禁止绕过 Allow/Deny 卡片或自动点击 Allow。登录、验证码及授权决定由用户本人处理。禁止打印 `secret.key`、`current-mcp-url.txt`、`lead.key` 或 `current-lead-mcp-url.txt` 的内容。
"#
        ),
        RuleLanguage::En => format!(
            r#"# GemLatch delegation rule

## Turn threshold

- Handle tasks needing `<= 2` tool calls and first-hand architectural judgments directly.
- Delegate tasks needing `>= 3` tool calls, such as broad code reconnaissance, multi-file edits, or build and test work, to Gemini Web.

## Two-phase funnel

1. Run `{recon}` for read-only reconnaissance (0 Allow popups). Capture paths, line numbers, and edge cases.
2. Use the `build` template for the scoped implementation and `{acceptance}` for commands the gateway runs locally. Batch edits into as few `safe_patch` calls as practical.

## Single-turn dispatch

Write the UTF-8 task file and run the dispatch script in one terminal call. Wait for its compact JSON result without polling. Replace the example task text and acceptance command. For recon, use `{recon}` and omit `{acceptance}`.

{snippet}

## Layered verification and 2-round circuit breaker

1. Read the `<= 3 KiB` JSON first. Check `status`, `exit_code`, `changed_files`, `acceptance_passed`, `acceptance_summary`, `risk_points`, and `review`. Open the full report at `report_path` on demand.
2. Use `{review}` on high-risk changes so a second read-only session checks the diff.
3. Cap rework at 2 rounds per subtask. Reuse the chat with `{continuation}`. If the second round still fails acceptance, stop delegating and finish locally.

For ego cleanup, verify the original task is terminal, its receipt matches, and its report or patch is saved. Close only pages created for that task. Keep user pages, pages under user control, and conversations still generating, being verified, or awaiting continuation.

## Exit codes and human approval

| Exit code | Status | Action |
| --- | --- | --- |
| `0` | `completed` | Proceed to layered verification |
| `1` | `local_error` | Check arguments and local preflight |
| `2` | `failed` | Inspect `summary`, `blockers`, and acceptance results |
| `3` | `needs_input` | Ask the user or clarify in the active chat |
| `4` | `needs_human` | Ask the user to handle sign-in, CAPTCHA, or an Allow/Deny card |
| `5` | `timed_out` | Narrow the task or adjust the timeout |
| `6` | `cancelled` | Confirm the cancellation |
| `7` | `completed_unreported` | Inspect `web_reply_excerpt` and follow up in the active chat |
| **`10`** | **`gateway_unreachable`** | **STOP and ask the user to start the gateway with delegation enabled. Never silently fall back to spending host quota on a large task.** |
| `11` | `workspace_conflict` / `outside_gateway_root` | Check the gateway workspace and active tasks |
| `12` | `cdp_unavailable` | Check the Chrome debugging port and sign-in state |
| `13` | `gate_mismatch` | Check Gemini Web's UI mode and model |
| `14` | `review_rejected` | Rework based on review findings |
| `15` | `rate_limited` | Wait for the model cooldown indicated by `retry_after_sec` |

Never bypass Allow/Deny cards or auto-click Allow. The user handles sign-in, CAPTCHA, and approval decisions. Never print the contents of `secret.key`, `current-mcp-url.txt`, `lead.key`, or `current-lead-mcp-url.txt`.
"#
        ),
    };
    let body = if mode == RuleMode::Hybrid {
        match opts.lang {
            RuleLanguage::Zh => format!(
                r#"# GemLatch 委派规则（精简常驻版）

## 何时使用

- `<= 2` 次工具调用可完成的任务和需要亲自做出的架构判断，由主 Agent 直接处理。
- 需要 `>= 3` 次工具调用的代码勘察、多文件修改、构建测试或可并行隔离任务时，使用 GemLatch。

## 最短调用路径

1. 用 `code_context` 的 `patterns` / `symbols` / `paths` 显式锚点一次取证，不用自然语言猜搜索。
2. 多任务用 `batch_submit` 提交有界 manifest，写清验收、写入范围和幂等键；等待用 `batch_wait` 的 `wake_on="terminal"`。
3. 终态先看紧凑 `results`、`report_handle` 与 `merge_readiness`，大日志和完整 patch 按句柄读取，不逐项盲合。
4. 单会话派发使用 {script}；完整命令模板、恢复流程、退出码与两轮熔断见按需技能 `gemlatch-delegation`。

## 安全边界

- 禁止绕过或自动点击 Allow/Deny、登录或验证码；这些决定由用户本人完成。
- 网关不可达时停止，不静默回退消耗宿主配额；高风险变更保留交叉审查与本地验收。
- 禁止打印或写入 `secret.key`、`current-mcp-url.txt`、`lead.key`、`current-lead-mcp-url.txt` 或任何凭证。
"#
            ),
            RuleLanguage::En => format!(
                r#"# GemLatch delegation rule (concise resident policy)

## When to use

- Handle tasks needing `<= 2` tool calls and first-hand architectural judgments directly.
- Use GemLatch for work needing `>= 3` tool calls: broad reconnaissance, multi-file edits, build/test loops, or parallel isolated tasks.

## Shortest path

1. Use `code_context` with explicit `patterns` / `symbols` / `paths` anchors in one call; do not guess with natural-language search.
2. For multiple tasks, call `batch_submit` with a bounded manifest, acceptance, write scope, and idempotency key; wait with `batch_wait` and `wake_on="terminal"`.
3. At terminal state, inspect compact `results`, `report_handle`, and `merge_readiness`; fetch large logs and full patches by handle instead of merging blindly.
4. For single-session dispatch, use {script}. Load the on-demand `gemlatch-delegation` skill for the full command templates, recovery procedure, exit codes, and two-round circuit breaker.

## Safety boundary

- Never bypass or auto-click Allow/Deny, sign-in, or CAPTCHA; the user makes those decisions.
- Stop when the gateway is unreachable instead of silently consuming host quota; keep cross-review and local acceptance for high-risk changes.
- Never print or write `secret.key`, `current-mcp-url.txt`, `lead.key`, `current-lead-mcp-url.txt`, or any credential.
"#
            ),
        }
    } else {
        full_body
    };
    let host_checks = match (opts.lang, mode) {
        (RuleLanguage::Zh, RuleMode::Hybrid) => {
            r#"## 宿主检查

- 先确认实际可用的工具；正常等待超时不等于失败。按需加载技能查看进度、取消与本机回退说明。"#
        }
        (RuleLanguage::En, RuleMode::Hybrid) => {
            r#"## Host checks

- Confirm the actual tool inventory. A healthy wait timeout is not a failure. Load the skill for progress, cancellation and local fallback."#
        }
        (RuleLanguage::Zh, _) => {
            r#"## 宿主发现、进度与取消

- 批次派发前先确认宿主实际列出的工具和相关权限。不要假设 `batch_cancel`、`batch_list` 或其他可选工具已启用，也不要绕过宿主限制。
- 用 `batch_wait` 等待终态，把返回的 `next_token` 传给下一次的 `after_token`。仅在宿主支持 MCP 进度时期待心跳；否则接受有界等待。遇到 `continue_wait`，按建议超时继续等待同一批次；`resync_required` 时从 `batch_status` 重新同步。
- 仅在用户要求取消且宿主提供相应工具时，用已知批次 ID 调用 `batch_cancel`。如果工具没有安装，而且本机 CLI 路径已获授权，可用 `gemlatch task batch-cancel <batch-id>`；不要把 CLI 当作绕过限制的手段。不要默认传 `--abort-inflight`。用 `batch_status` 或 `gemlatch task batch-status <batch-id> --summary` 核验结果。
- 网关不可达时停止并报告。提交回执丢失不等于未提交；先核对已知批次或沿用原幂等键，不要重发任务或静默切到宿主模型。"#
        }
        (RuleLanguage::En, _) => {
            r#"## Host discovery, progress and cancellation

- Confirm tool discovery and permissions in the active host before submitting. Do not assume `batch_cancel`, `batch_list`, or other optional tools are enabled, and do not bypass host restrictions.
- Use `batch_wait` for terminal state and pass its `next_token` back as `after_token`. Expect heartbeats only when the host supports MCP progress; otherwise accept the bounded wait. On `continue_wait`, wait again for the same batch using the suggested timeout. When `resync_required` is set, resynchronize with `batch_status`.
- Cancel a known batch only when the user requests it. Use `batch_cancel` if exposed. If it is not installed and the local CLI route is separately authorized, use `gemlatch task batch-cancel <batch-id>`; never use CLI as a workaround for a host restriction. Do not pass `--abort-inflight` by default. Verify with `batch_status` or `gemlatch task batch-status <batch-id> --summary`.
- Stop and report when the gateway is unreachable. A lost submit response does not mean nothing was submitted. Check the known batch or reuse the original idempotency key; never resend blindly or silently switch to the host model."#
        }
    };
    let body = format!("{body}\n{host_checks}\n");
    if mode == RuleMode::Skill {
        let (name, trigger) = match (opts.lang, hybrid_skill) {
            (RuleLanguage::Zh, true) => (
                "gemlatch-delegation",
                "当常驻 GemLatch 规则判断需要完整派发命令、恢复流程、退出码或并发编排手册时按需加载。",
            ),
            (RuleLanguage::Zh, false) => (
                "gemlatch-delegation",
                "仅当用户明确要求使用 GemLatch 或委派给 Gemini Web 时（例如“用 gemlatch”“委派给 gemini”“让 Gemini 处理”），才加载并执行本技能；平时不要自动触发，也不要在网关未启动时主动尝试委派。",
            ),
            (RuleLanguage::En, true) => (
                "gemlatch-delegation",
                "Load on demand when the resident GemLatch rule needs the full dispatch templates, recovery procedure, exit-code table, or parallel orchestration guide.",
            ),
            (RuleLanguage::En, false) => (
                "gemlatch-delegation",
                "Use only when the user explicitly asks for GemLatch or delegation to Gemini Web (for example \"use gemlatch\", \"delegate to gemini\", or \"let Gemini handle this\"). Do not trigger automatically during normal work, and do not attempt delegation when the gateway is not running.",
            ),
        };
        let heading = match opts.lang {
            RuleLanguage::Zh => "# GemLatch 委派技能",
            RuleLanguage::En => "# GemLatch delegation skill",
        };
        return Ok(format!(
            "---\nname: {name}\ndescription: \"{trigger}\"\n---\n{heading}\n\n{body}"
        ));
    }
    Ok(match opts.agent {
        RuleAgent::Antigravity => {
            format!("---\ntrigger: always_on\ndescription: \"{description}\"\n---\n{body}")
        }
        RuleAgent::Claude => format!("{CLAUDE_START}\n{body}{CLAUDE_END}\n"),
        RuleAgent::Cursor => {
            format!("---\ndescription: \"{description}\"\nalwaysApply: true\n---\n{body}")
        }
        RuleAgent::Codex => format!("{CODEX_START}\n{body}{CODEX_END}\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn options(agent: RuleAgent, dir: &Path) -> InstallRuleOptions {
        InstallRuleOptions {
            agent,
            mention: "gemlatch".into(),
            lang: RuleLanguage::Zh,
            scope: None,
            mode: RuleMode::AlwaysOn,
            project_dir: Some(dir.into()),
            dispatch_script: Some(dir.join("path with spaces").join(DISPATCH_SCRIPT)),
            ui_mode: None,
            web_model: None,
            output: None,
            skill_output: None,
            dry_run: false,
            force: false,
        }
    }

    #[test]
    fn renders_each_agent_in_both_languages_with_native_dispatch_flags() {
        let dir = tempdir().unwrap();
        for agent in [
            RuleAgent::Antigravity,
            RuleAgent::Claude,
            RuleAgent::Cursor,
            RuleAgent::Codex,
        ] {
            for (lang, heading) in [
                (RuleLanguage::Zh, "# GemLatch 委派规则"),
                (RuleLanguage::En, "# GemLatch delegation rule"),
            ] {
                let mut opts = options(agent, dir.path());
                opts.lang = lang;
                opts.mention = " @MY ".into();
                opts.ui_mode = Some("task".into());
                opts.web_model = Some("Pro,Thinking".into());
                let script = opts.dispatch_script.as_deref().unwrap();
                let rule = render_rule(&opts, script).unwrap();

                match agent {
                    RuleAgent::Antigravity => {
                        assert!(rule.starts_with("---\ntrigger: always_on\ndescription: \""));
                        assert!(!rule.contains("alwaysApply:"));
                    }
                    RuleAgent::Claude => {
                        assert!(rule.starts_with(&format!("{CLAUDE_START}\n{heading}")));
                        assert!(rule.ends_with(&format!("{CLAUDE_END}\n")));
                        assert!(!rule.contains("\n---\n"));
                    }
                    RuleAgent::Cursor => {
                        assert!(rule.starts_with("---\ndescription: \""));
                        assert!(rule.contains("\nalwaysApply: true\n---\n"));
                        assert!(!rule.contains("trigger:"));
                    }
                    RuleAgent::Codex => {
                        assert!(rule.starts_with(&format!("{CODEX_START}\n{heading}")));
                        assert!(rule.ends_with(&format!("{CODEX_END}\n")));
                    }
                }
                let [
                    task_file,
                    mention,
                    auto_switch_workspace,
                    ui_mode,
                    web_model,
                    cross_review,
                    acceptance,
                ] = if cfg!(windows) {
                    [
                        "-TaskFile",
                        "-Mention",
                        "-AutoSwitchWorkspace",
                        "-UiMode",
                        "-WebModel",
                        "-CrossReview",
                        "-Acceptance",
                    ]
                } else {
                    [
                        "--task-file",
                        "--mention",
                        "--auto-switch-workspace",
                        "--ui-mode",
                        "--web-model",
                        "--cross-review",
                        "--acceptance",
                    ]
                };
                for expected in [
                    heading,
                    &shell_literal(script.to_str().unwrap()),
                    &format!(
                        "{mention} 'MY' {auto_switch_workspace} {ui_mode} 'task' {web_model} 'Pro,Thinking'"
                    ),
                    task_file,
                    cross_review,
                    acceptance,
                    "`<= 2`",
                    "`>= 3`",
                    "`<= 3 KiB`",
                    "`report_path`",
                    "**`10`**",
                    "`gateway_unreachable`",
                    "| `15` | `rate_limited` |",
                    "STOP",
                    "Allow/Deny",
                    "`secret.key`",
                    "`current-mcp-url.txt`",
                ] {
                    assert!(rule.contains(expected), "missing {expected}");
                }
                assert!(!rule.contains("@MY"));
            }
        }
    }

    #[test]
    fn validates_snippet_arguments_before_writing() {
        let dir = tempdir().unwrap();
        let mut opts = options(RuleAgent::Cursor, dir.path());
        opts.mention = "@".into();
        let err = install_rule(&opts, &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("--mention"));
        for bad in [
            "a\nb",
            "a\rb",
            "a\tb",
            "a\u{007f}b",
            "a'b",
            "a\"b",
            "a’b",
            "a\u{2028}b",
        ] {
            for option in ["--mention", "--ui-mode", "--web-model"] {
                let mut opts = options(RuleAgent::Cursor, dir.path());
                match option {
                    "--mention" => opts.mention = bad.into(),
                    "--ui-mode" => opts.ui_mode = Some(bad.into()),
                    _ => opts.web_model = Some(bad.into()),
                }
                let err = install_rule(&opts, &mut Vec::new()).unwrap_err();
                assert!(err.to_string().contains(option));
            }
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn resolves_global_destinations_with_native_separators() {
        let dir = tempdir().unwrap();
        let home = home_dir().unwrap();
        for (agent, expected) in [
            (
                RuleAgent::Antigravity,
                home.join(".gemini")
                    .join("config")
                    .join("rules")
                    .join("gemlatch-delegation.md"),
            ),
            (RuleAgent::Claude, home.join(".claude").join("CLAUDE.md")),
            (RuleAgent::Codex, home.join(".codex").join("AGENTS.md")),
        ] {
            let opts = options(agent, dir.path());
            assert_eq!(
                resolve_target(&opts).unwrap().as_os_str(),
                expected.as_os_str()
            );
        }
    }

    #[test]
    fn resolves_project_destinations_and_cursor_override() {
        let dir = tempdir().unwrap();
        for (agent, expected) in [
            (
                RuleAgent::Antigravity,
                dir.path()
                    .join(".agents")
                    .join("rules")
                    .join("gemlatch-delegation.md"),
            ),
            (RuleAgent::Claude, dir.path().join("CLAUDE.md")),
            (RuleAgent::Codex, dir.path().join("AGENTS.md")),
            (
                RuleAgent::Cursor,
                dir.path()
                    .join(".cursor")
                    .join("rules")
                    .join("gemlatch-delegation.mdc"),
            ),
        ] {
            let mut opts = options(agent, dir.path());
            if agent != RuleAgent::Cursor {
                opts.scope = Some(RuleScope::Project);
            }
            assert_eq!(
                resolve_target(&opts).unwrap().as_os_str(),
                expected.as_os_str()
            );
        }
        let mut opts = options(RuleAgent::Cursor, dir.path());
        opts.scope = Some(RuleScope::Global);
        let err = install_rule(&opts, &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains(".cursor/rules/"));
        assert!(err.to_string().contains("--output"));
        let override_path = dir.path().join("override.mdc");
        opts.output = Some(override_path.clone());
        assert_eq!(resolve_target(&opts).unwrap(), override_path);
    }

    #[test]
    fn skill_mode_writes_skill_md_with_on_demand_frontmatter() {
        let dir = tempdir().unwrap();
        let home = home_dir().unwrap();
        for (agent, expected) in [
            (
                RuleAgent::Antigravity,
                home.join(".gemini")
                    .join("config")
                    .join("skills")
                    .join("gemlatch-delegation")
                    .join("SKILL.md"),
            ),
            (
                RuleAgent::Claude,
                home.join(".claude")
                    .join("skills")
                    .join("gemlatch-delegation")
                    .join("SKILL.md"),
            ),
            (
                RuleAgent::Cursor,
                dir.path()
                    .join(".cursor")
                    .join("skills")
                    .join("gemlatch-delegation")
                    .join("SKILL.md"),
            ),
        ] {
            let mut opts = options(agent, dir.path());
            opts.mode = RuleMode::Skill;
            assert_eq!(
                resolve_target(&opts).unwrap().as_os_str(),
                expected.as_os_str()
            );
        }
        let mut opts = options(RuleAgent::Claude, dir.path());
        opts.mode = RuleMode::Skill;
        opts.scope = Some(RuleScope::Project);
        assert_eq!(
            resolve_target(&opts).unwrap(),
            dir.path()
                .join(".claude")
                .join("skills")
                .join("gemlatch-delegation")
                .join("SKILL.md")
        );
        let rule = render_rule(&opts, &dir.path().join("dispatch-delegate.ps1")).unwrap();
        assert!(rule.starts_with("---\nname: gemlatch-delegation\ndescription: \""));
        assert!(rule.contains("不要自动触发"));
        assert!(!rule.contains("trigger: always_on"));
        assert!(!rule.contains("alwaysApply: true"));
        opts.lang = RuleLanguage::En;
        let rule = render_rule(&opts, &dir.path().join("dispatch-delegate.ps1")).unwrap();
        assert!(rule.contains("Do not trigger automatically"));
    }

    #[test]
    fn dispatch_discovery_orders_portable_source_tree_and_fallback_paths() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("examples").join(DISPATCH_SCRIPT);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "").unwrap();
        for profile in ["debug", "release"] {
            let exe_dir = dir.path().join("target").join(profile);
            let portable = exe_dir.join("examples").join(DISPATCH_SCRIPT);
            assert_eq!(find_dispatch_script(&exe_dir), (source.clone(), true));
            fs::create_dir_all(portable.parent().unwrap()).unwrap();
            fs::write(&portable, "").unwrap();
            assert_eq!(find_dispatch_script(&exe_dir), (portable, true));
        }
        let exe_dir = dir.path().join("bin");
        assert_eq!(
            find_dispatch_script(&exe_dir),
            (exe_dir.join("examples").join(DISPATCH_SCRIPT), false)
        );
    }

    #[test]
    fn claude_appends_idempotently_and_updates_only_its_block() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("CLAUDE.md");
        let mut opts = options(RuleAgent::Claude, dir.path());
        opts.output = Some(path.clone());
        let prefix = "# User instructions\r\n\r\nKeep these trailing spaces.  ";
        fs::write(&path, prefix).unwrap();

        install_rule(&opts, &mut Vec::new()).unwrap();
        let first = fs::read_to_string(&path).unwrap();
        assert!(first.starts_with(&format!("{prefix}\r\n\r\n{CLAUDE_START}\r\n")));
        assert!(first.ends_with(&format!("{CLAUDE_END}\r\n")));
        install_rule(&opts, &mut Vec::new()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), first);

        let suffix = "\r\n# More user instructions\n";
        fs::write(&path, format!("{first}{suffix}")).unwrap();
        opts.lang = RuleLanguage::En;
        install_rule(&opts, &mut Vec::new()).unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.starts_with(&format!(
            "{prefix}\r\n\r\n{CLAUDE_START}\r\n# GemLatch delegation rule\r\n"
        )));
        assert!(updated.ends_with(&format!("{CLAUDE_END}\r\n{suffix}")));
        assert_eq!(updated.matches(CLAUDE_START).count(), 1);
        assert_eq!(updated.matches(CLAUDE_END).count(), 1);
    }

    #[test]
    fn claude_preserves_unpaired_reversed_and_repeated_markers() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("CLAUDE.md");
        let mut opts = options(RuleAgent::Claude, dir.path());
        opts.output = Some(path.clone());
        opts.force = true;
        for text in [
            CLAUDE_START.to_owned(),
            CLAUDE_END.to_owned(),
            format!("{CLAUDE_END}\nuser text\n{CLAUDE_START}"),
            format!("{CLAUDE_START}\n{CLAUDE_START}\n{CLAUDE_END}"),
        ] {
            fs::write(&path, &text).unwrap();
            assert!(
                install_rule(&opts, &mut Vec::new())
                    .unwrap_err()
                    .to_string()
                    .contains("markers")
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn standalone_rules_require_force_for_different_existing_content() {
        let dir = tempdir().unwrap();
        for agent in [RuleAgent::Antigravity, RuleAgent::Cursor] {
            let mut opts = options(agent, dir.path());
            let path = dir.path().join(format!("{agent:?}.md"));
            opts.output = Some(path.clone());
            fs::write(&path, "editor's rule\n").unwrap();

            let err = install_rule(&opts, &mut Vec::new()).unwrap_err();
            assert!(err.to_string().contains("--force"));
            assert_eq!(fs::read_to_string(&path).unwrap(), "editor's rule\n");

            opts.force = true;
            install_rule(&opts, &mut Vec::new()).unwrap();
            let expected = render_rule(&opts, opts.dispatch_script.as_deref().unwrap()).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), expected);
            opts.force = false;
            install_rule(&opts, &mut Vec::new()).unwrap();
        }
    }

    #[test]
    fn dry_run_prints_target_and_rule_without_creating_parent() {
        let dir = tempdir().unwrap();
        let mut opts = options(RuleAgent::Cursor, dir.path());
        opts.dry_run = true;
        let mut output = Vec::new();
        install_rule(&opts, &mut output).unwrap();
        let target = resolve_target(&opts).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.starts_with(&format!("Target: {}\n\n---\n", target.display())));
        assert!(output.contains("alwaysApply: true"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn codex_project_install_preserves_and_updates_existing_agents_instructions() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("AGENTS.md");
        fs::write(
            &target,
            "# Existing project guidance\n\nKeep this paragraph.\n",
        )
        .unwrap();
        let mut opts = options(RuleAgent::Codex, dir.path());
        opts.scope = Some(RuleScope::Project);
        opts.output = Some(target.clone());

        install_rule(&opts, &mut Vec::new()).unwrap();
        let first = fs::read_to_string(&target).unwrap();
        assert!(first.starts_with("# Existing project guidance\n\nKeep this paragraph."));
        let expected_mention = if cfg!(windows) {
            "-Mention 'gemlatch'"
        } else {
            "--mention 'gemlatch'"
        };
        assert!(first.contains(CODEX_START));
        assert!(first.contains(expected_mention));

        opts.mention = "new-app".into();
        install_rule(&opts, &mut Vec::new()).unwrap();
        let updated = fs::read_to_string(&target).unwrap();
        assert!(updated.starts_with("# Existing project guidance\n\nKeep this paragraph."));
        assert!(updated.contains("new-app"));
        assert!(!updated.contains(expected_mention));
        assert_eq!(updated.matches(CODEX_START).count(), 1);
        assert_eq!(updated.matches(CODEX_END).count(), 1);
    }

    #[test]
    fn codex_install_refuses_malformed_markers_without_losing_user_content() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("AGENTS.md");
        let original = "# User instructions\n<!-- GEMLATCH_CODEX_RULE:START -->\nmissing end";
        fs::write(&target, original).unwrap();
        let mut opts = options(RuleAgent::Codex, dir.path());
        opts.scope = Some(RuleScope::Project);
        opts.output = Some(target.clone());
        opts.force = true;

        let error = install_rule(&opts, &mut Vec::new()).unwrap_err();
        assert!(error.to_string().contains("markers"));
        assert_eq!(fs::read_to_string(target).unwrap(), original);
    }

    #[test]
    fn codex_fresh_config_discovers_exactly_the_five_default_tools() {
        for existing in ["", "model = \"gpt-5\"\n", "# keep comment\r\n"] {
            let updated = update_codex_mcp_config(existing).unwrap();
            assert!(updated.starts_with(existing));
            assert_eq!(updated.matches(CODEX_MCP_SECTION_HEADER).count(), 1);
            let parsed = toml::from_str::<toml::Value>(&updated).unwrap();
            let server = &parsed["mcp_servers"]["gemlatch"];
            assert_eq!(server["url"].as_str(), Some("http://127.0.0.1:3006/mcp"));
            assert_eq!(
                server["bearer_token_env_var"].as_str(),
                Some("GEMLATCH_MCP_KEY")
            );
            let names: Vec<_> = server["enabled_tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap())
                .collect();
            assert_eq!(
                names,
                [
                    "workspace_snapshot",
                    "code_context",
                    "batch_submit",
                    "batch_status",
                    "batch_wait",
                ]
            );
            if existing.contains("\r\n") {
                assert!(!updated.replace("\r\n", "").contains('\n'));
            }
            assert_eq!(update_codex_mcp_config(&updated).unwrap(), updated);
        }
    }

    #[test]
    fn codex_reinstall_preserves_explicit_permission_and_transport_choices() {
        for managed in [
            "enabled_tools = []\n",
            "enabled_tools = [\"workspace_snapshot\"]\n",
            "enabled_tools = [\"workspace_snapshot\", \"batch_cancel\"]\n",
            "disabled_tools = [\"batch_cancel\"]\n",
            "",
        ] {
            let existing = format!(
                "# owner comment\r\n[mcp_servers.gemlatch]\r\nurl = \"http://127.0.0.1:3931/mcp\"\r\n{}\r\n[mcp_servers.other]\r\nurl = \"http://127.0.0.1:3929/mcp\"\r\n",
                managed.replace('\n', "\r\n")
            );
            assert_eq!(update_codex_mcp_config(&existing).unwrap(), existing);
        }
        let inline =
            "mcp_servers.gemlatch = { url = \"http://127.0.0.1:3931/mcp\", enabled_tools = [] }\n";
        assert_eq!(update_codex_mcp_config(inline).unwrap(), inline);
    }

    #[test]
    fn codex_dry_run_renders_only_new_adapter_and_never_echoes_existing_config() {
        let dir = tempdir().unwrap();
        let mut opts = options(RuleAgent::Codex, dir.path());
        opts.scope = Some(RuleScope::Project);
        opts.dry_run = true;
        let path = dir.path().join(".codex").join("config.toml");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let unrelated = "[mcp_servers.other]\nhttp_headers = { X_TOKEN = \"fake-other-secret\" }\n";
        let existing_adapter = "[mcp_servers.gemlatch]\nhttp_headers = { X_TOKEN = \"fake-existing-secret\" }\nenabled_tools = []\n";

        for (existing, should_add) in [
            (unrelated.to_owned(), true),
            (format!("{unrelated}\n{existing_adapter}"), false),
        ] {
            fs::write(&path, &existing).unwrap();
            let mut preview = Vec::new();
            install_rule(&opts, &mut preview).unwrap();
            let preview = String::from_utf8(preview).unwrap();
            assert!(!preview.contains("fake-other-secret"));
            assert!(!preview.contains("fake-existing-secret"));
            assert!(!preview.contains("[mcp_servers.other]"));
            assert_eq!(preview.contains(CODEX_MCP_SECTION_HEADER), should_add);
            assert_eq!(preview.contains("kept unchanged"), !should_add);
            assert_eq!(fs::read_to_string(&path).unwrap(), existing);
            assert!(!dir.path().join("AGENTS.md").exists());
        }
    }

    #[test]
    fn codex_invalid_config_is_reported_without_echoing_the_source_line() {
        let malformed = "http_headers = { X_TOKEN = \"not-a-real-token\"";
        let message = update_codex_mcp_config(malformed).unwrap_err().to_string();
        assert!(message.contains("invalid TOML"));
        assert!(!message.contains("not-a-real-token"));
        assert!(update_codex_mcp_config("mcp_servers.gemlatch = 42\n").is_err());
    }

    #[test]
    fn hybrid_skill_host_checks_cover_discovery_progress_and_safe_cancellation() {
        let dir = tempdir().unwrap();
        for agent in [
            RuleAgent::Antigravity,
            RuleAgent::Claude,
            RuleAgent::Cursor,
            RuleAgent::Codex,
        ] {
            for lang in [RuleLanguage::En, RuleLanguage::Zh] {
                let mut opts = options(agent, dir.path());
                opts.mode = RuleMode::Hybrid;
                opts.lang = lang;
                let script = opts.dispatch_script.as_deref().unwrap();
                let rule = render_rule(&opts, script).unwrap();
                let skill = render_skill(&opts, script).unwrap();
                assert!(rule.contains("gemlatch-delegation"));
                assert!(!rule.contains("batch-cancel <batch-id>"));
                for anchor in [
                    "batch_cancel",
                    "batch_wait",
                    "next_token",
                    "after_token",
                    "continue_wait",
                    "resync_required",
                    "gemlatch task batch-cancel <batch-id>",
                    "gemlatch task batch-status <batch-id> --summary",
                    "--abort-inflight",
                    "gateway_unreachable",
                ] {
                    assert!(
                        skill.contains(anchor),
                        "{agent:?} {lang:?}: missing {anchor}"
                    );
                }
                assert!(skill.len() > rule.len());
            }
        }
    }

    #[test]
    fn hybrid_install_writes_short_rule_and_full_skill_with_explicit_paths() {
        let dir = tempdir().unwrap();
        let rule_path = dir.path().join("AGENTS.md");
        let skill_path = dir
            .path()
            .join(".agents")
            .join("skills")
            .join(SKILL_DIR_NAME)
            .join("SKILL.md");
        let mut opts = options(RuleAgent::Codex, dir.path());
        opts.mode = RuleMode::Hybrid;
        opts.output = Some(rule_path.clone());
        opts.skill_output = Some(skill_path.clone());
        opts.dispatch_script = Some(dir.path().join(DISPATCH_SCRIPT));

        install_rule(&opts, &mut Vec::new()).unwrap();
        let rule = fs::read_to_string(&rule_path).unwrap();
        let skill = fs::read_to_string(&skill_path).unwrap();
        assert!(rule.contains("精简常驻版"));
        assert!(rule.contains("code_context"));
        assert!(rule.contains("batch_wait"));
        assert!(rule.contains("安全边界"));
        assert!(!rule.contains("| `15` | `rate_limited` |"));
        assert!(skill.starts_with("---\nname: gemlatch-delegation\ndescription: \""));
        assert!(skill.contains("| `15` | `rate_limited` |"));
        install_rule(&opts, &mut Vec::new()).unwrap();
        assert_eq!(fs::read_to_string(&rule_path).unwrap(), rule);
        assert_eq!(fs::read_to_string(&skill_path).unwrap(), skill);
    }

    #[test]
    fn guard_rejects_lead_runtime_credentials_and_rules_protect_them() {
        let dir = tempdir().unwrap();
        let runtime = dir.path().join(".runtime");
        for name in [
            "secret.key",
            "current-mcp-url.txt",
            "lead.key",
            "current-lead-mcp-url.txt",
        ] {
            let err = guard_runtime_credentials(&runtime.join(name)).unwrap_err();
            assert!(err.to_string().contains("runtime credential files"));
        }
        assert!(guard_runtime_credentials(&runtime.join("other.txt")).is_ok());

        for lang in [RuleLanguage::Zh, RuleLanguage::En] {
            let mut opts = options(RuleAgent::Antigravity, dir.path());
            opts.lang = lang;
            let rule = render_rule(&opts, opts.dispatch_script.as_deref().unwrap()).unwrap();
            for secret in [
                "`secret.key`",
                "`current-mcp-url.txt`",
                "`lead.key`",
                "`current-lead-mcp-url.txt`",
            ] {
                assert!(rule.contains(secret), "missing {secret}");
            }
        }
    }
}
