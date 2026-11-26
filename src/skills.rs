//! Portable Agent Skills: discover metadata first, load instructions on demand.
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const MAX_SKILL_BYTES: u64 = 256 * 1024;
const MAX_BUNDLE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_BUNDLE_FILES: usize = 256;

#[derive(Clone, Debug)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub dir: PathBuf,
}

#[derive(Deserialize)]
struct Frontmatter {
    name: String,
    description: String,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn parse(path: &Path) -> Result<(Frontmatter, String)> {
    if fs::metadata(path)?.len() > MAX_SKILL_BYTES {
        bail!("SKILL.md 超过 256 KiB")
    }
    let content =
        fs::read_to_string(path).with_context(|| format!("读取 {} 失败", path.display()))?;
    let mut lines = content.lines();
    if lines.next() != Some("---") {
        bail!("SKILL.md 缺少 YAML frontmatter")
    }
    let mut header = String::new();
    let mut closed = false;
    for line in lines.by_ref() {
        if line == "---" {
            closed = true;
            break;
        }
        header.push_str(line);
        header.push('\n');
    }
    if !closed {
        bail!("SKILL.md 的 YAML frontmatter 未结束")
    }
    let meta: Frontmatter = serde_yaml::from_str(&header).context("SKILL.md 元数据无效")?;
    if !valid_name(&meta.name)
        || meta.description.trim().is_empty()
        || meta.description.len() > 1024
        || meta
            .description
            .chars()
            .any(|ch| ch.is_control() && ch != '\n')
    {
        bail!("技能 name 或 description 不符合 Agent Skills 规范")
    }
    Ok((meta, lines.collect::<Vec<_>>().join("\n")))
}

fn personal_root() -> Result<PathBuf> {
    Ok(PathBuf::from(std::env::var_os("HOME").context("HOME 未设置")?).join(".agents/skills"))
}
fn project_root(workspace: &Path) -> PathBuf {
    workspace.join(".agents/skills")
}

pub fn discover(workspace: &Path) -> Result<Vec<Skill>> {
    let mut found = Vec::new();
    for root in [project_root(workspace), personal_root()?] {
        if !root.is_dir() {
            continue;
        }
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let dir = entry.path();
            let path = dir.join("SKILL.md");
            let Ok((meta, _)) = parse(&path) else {
                continue;
            };
            if dir.file_name().and_then(|s| s.to_str()) != Some(meta.name.as_str()) {
                continue;
            }
            if found.iter().any(|s: &Skill| s.name == meta.name) {
                continue;
            }
            found.push(Skill {
                name: meta.name,
                description: meta.description,
                dir: fs::canonicalize(dir)?,
            });
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

pub fn find(workspace: &Path, name: &str) -> Result<Skill> {
    if !valid_name(name) {
        bail!("无效的技能名称")
    }
    discover(workspace)?
        .into_iter()
        .find(|s| s.name == name)
        .with_context(|| format!("未安装技能 {name}；用 R --skills 查看"))
}

pub fn instructions(skill: &Skill) -> Result<String> {
    let (meta, body) = parse(&skill.dir.join("SKILL.md"))?;
    if meta.name != skill.name {
        bail!("技能名称已变化")
    }
    Ok(body)
}

pub fn render_instructions(body: &str, args: &str) -> String {
    let pattern = regex::Regex::new(r"\\?\$(?:ARGUMENTS(?:\[(\d{1,2})\])?|(\d{1,2}))").unwrap();
    let words: Vec<_> = args.split_whitespace().collect();
    let mut substituted = false;
    let rendered = pattern
        .replace_all(body, |captures: &regex::Captures<'_>| {
            let matched = captures.get(0).unwrap().as_str();
            if let Some(stripped) = matched.strip_prefix('\\') {
                return stripped.to_owned();
            }
            if let Some(index) = captures.get(1).or_else(|| captures.get(2)) {
                let value = words.get(index.as_str().parse::<usize>().unwrap_or(usize::MAX));
                if let Some(value) = value {
                    substituted = true;
                    return (*value).to_owned();
                }
                return matched.to_owned();
            }
            substituted = true;
            args.to_owned()
        })
        .into_owned();
    if !args.is_empty() && !substituted {
        format!("{rendered}\n\nARGUMENTS: {args}")
    } else {
        rendered
    }
}

pub fn catalog(skills: &[Skill]) -> String {
    let mut out = String::new();
    for skill in skills.iter().take(64) {
        let row = format!(
            "\n- {}: {} ({})",
            skill.name,
            skill.description.replace('\n', " "),
            skill.dir.join("SKILL.md").display()
        );
        if out.len() + row.len() > 12 * 1024 {
            break;
        }
        out.push_str(&row);
    }
    out
}

fn copy_tree(source: &Path, dest: &Path, count: &mut usize, bytes: &mut u64) -> Result<()> {
    fs::create_dir(dest)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let kind = entry.file_type()?;
        let target = dest.join(name);
        if kind.is_symlink() {
            bail!("技能包包含符号链接，拒绝安装：{}", entry.path().display())
        }
        *count += 1;
        if *count > MAX_BUNDLE_FILES {
            bail!("技能包文件过多")
        }
        if kind.is_dir() {
            copy_tree(&entry.path(), &target, count, bytes)?;
        } else if kind.is_file() {
            *bytes += entry.metadata()?.len();
            if *bytes > MAX_BUNDLE_BYTES {
                bail!("技能包超过 16 MiB")
            }
            fs::copy(entry.path(), target)?;
        } else {
            bail!("技能包包含非常规文件")
        }
    }
    Ok(())
}

fn archive_path(path: &Path) -> Result<PathBuf> {
    let mut parts = path.components();
    if !matches!(parts.next(), Some(std::path::Component::Normal(_))) {
        bail!("GitHub 归档路径无效")
    }
    let mut relative = PathBuf::new();
    for part in parts {
        let std::path::Component::Normal(name) = part else {
            bail!("GitHub 归档包含不安全路径")
        };
        relative.push(name);
    }
    Ok(relative)
}

fn archive_skill_path(archive: &Path, fragment: Option<&str>) -> Result<PathBuf> {
    let decoder = flate2::read::GzDecoder::new(fs::File::open(archive)?);
    let mut tar = tar::Archive::new(decoder);
    let mut candidates = Vec::new();
    let mut count = 0;
    for entry in tar.entries()? {
        let entry = entry?;
        count += 1;
        if count > 20_000 {
            bail!("GitHub 归档条目过多")
        }
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = archive_path(&entry.path()?)?;
        if path.file_name().is_some_and(|s| s == "SKILL.md") {
            let parent = path.parent().unwrap();
            if parent.as_os_str().is_empty() || parent.parent() == Some(Path::new("skills")) {
                candidates.push(parent.to_path_buf());
            }
        }
    }
    if let Some(fragment) = fragment {
        let path = PathBuf::from(fragment);
        if path
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            bail!("技能子目录无效")
        }
        if candidates.contains(&path) {
            return Ok(path);
        }
        bail!("指定的 GitHub 子目录中没有 SKILL.md")
    }
    if candidates.contains(&PathBuf::new()) {
        return Ok(PathBuf::new());
    }
    match candidates.as_slice() {
        [only] => Ok(only.clone()),
        [] => bail!("仓库没有可识别的 SKILL.md；请在 URL 后加 #skills/技能目录"),
        _ => bail!("仓库包含多个技能；请在 URL 后加 #skills/技能目录"),
    }
}

fn extract_skill_archive(archive: &Path, chosen: &Path, dest: &Path) -> Result<()> {
    fs::create_dir(dest)?;
    let decoder = flate2::read::GzDecoder::new(fs::File::open(archive)?);
    let mut tar = tar::Archive::new(decoder);
    let mut files = 0;
    let mut bytes = 0u64;
    for entry in tar.entries()? {
        let mut entry = entry?;
        let relative = archive_path(&entry.path()?)?;
        if !relative.starts_with(chosen) {
            continue;
        }
        let within = relative.strip_prefix(chosen)?;
        if within.as_os_str().is_empty() {
            continue;
        }
        files += 1;
        if files > MAX_BUNDLE_FILES {
            bail!("技能包文件过多")
        }
        let target = dest.join(within);
        if entry.header().entry_type().is_dir() {
            fs::create_dir_all(&target)?;
        } else if entry.header().entry_type().is_file() {
            bytes += entry.size();
            if bytes > MAX_BUNDLE_BYTES {
                bail!("技能包超过 16 MiB")
            }
            fs::create_dir_all(target.parent().unwrap())?;
            let mut output = fs::File::create(&target)?;
            std::io::copy(&mut entry, &mut output)?;
        } else {
            bail!("技能包包含软链接或非常规文件")
        }
    }
    parse(&dest.join("SKILL.md"))?;
    Ok(())
}

fn download_github_archive(owner: &str, repo: &str, output: &Path) -> Result<()> {
    for branch in ["main", "master"] {
        let url = format!("https://codeload.github.com/{owner}/{repo}/tar.gz/refs/heads/{branch}");
        let mut child = Command::new("curl")
            .args([
                "-q",
                "--fail",
                "--silent",
                "--show-error",
                "--max-time",
                "55",
                "--max-filesize",
                "26214400",
                "--output",
            ])
            .arg(output)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("无法启动 curl 下载 GitHub 归档")?;
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match child.try_wait()? {
                Some(status) if status.success() => return Ok(()),
                Some(_) => break,
                None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                None => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
    }
    bail!("GitHub 归档下载失败或超时（已尝试 main/master）")
}

fn github_source(source: &str) -> Result<(tempfile::TempDir, PathBuf)> {
    let url = reqwest::Url::parse(source)?;
    if url.scheme() != "https"
        || url.host_str() != Some("github.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
    {
        bail!("仅支持无凭据的 https://github.com/owner/repo[#子目录]")
    }
    let parts: Vec<_> = url
        .path_segments()
        .context("GitHub URL 无效")?
        .filter(|s| !s.is_empty())
        .collect();
    if parts.len() != 2
        || parts.iter().any(|s| {
            !s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
        })
    {
        bail!("GitHub URL 应为 https://github.com/owner/repo[#子目录]")
    }
    let temp = tempfile::tempdir()?;
    let archive = temp.path().join("source.tar.gz");
    download_github_archive(parts[0], parts[1].trim_end_matches(".git"), &archive)?;
    let chosen = archive_skill_path(&archive, url.fragment())?;
    let selected = temp.path().join("skill");
    extract_skill_archive(&archive, &chosen, &selected)?;
    Ok((temp, selected))
}

/// Parse TUI install requests, including a pasted GitHub URL followed by Chinese prose.
pub fn install_request(input: &str) -> Option<(String, bool)> {
    let rest = input.strip_prefix("/skill ")?.trim();
    let (global, source) = if let Some(rest) = rest.strip_prefix("install ") {
        rest.trim()
            .strip_prefix("--global ")
            .map_or((false, rest.trim()), |s| (true, s.trim()))
    } else if let Some(rest) = rest.strip_prefix("安装 ") {
        (false, rest.trim())
    } else if rest.starts_with("https://github.com/") {
        (false, rest)
    } else {
        return None;
    };
    let source = if source.starts_with("https://") {
        source
            .chars()
            .take_while(|ch| ch.is_ascii() && !ch.is_whitespace())
            .collect::<String>()
    } else {
        source.trim_matches(['\'', '"']).to_owned()
    };
    Some((source, global))
}

pub fn install(workspace: &Path, source: &str, global: bool) -> Result<Skill> {
    let remote = if source.starts_with("https://") {
        Some(github_source(source)?)
    } else {
        None
    };
    let source_path = remote
        .as_ref()
        .map(|(_, p)| p.clone())
        .unwrap_or_else(|| PathBuf::from(crate::files::expand_home(source)));
    let source_dir =
        if source_path.is_file() && source_path.file_name().is_some_and(|n| n == "SKILL.md") {
            source_path.parent().unwrap().to_path_buf()
        } else {
            source_path
        };
    let source_dir = fs::canonicalize(&source_dir)
        .with_context(|| format!("技能目录不存在：{}", source_dir.display()))?;
    let (meta, _) = parse(&source_dir.join("SKILL.md"))?;
    let workspace = fs::canonicalize(workspace).context("工作区不存在")?;
    let dest_root = if global {
        personal_root()?
    } else {
        project_root(&workspace)
    };
    fs::create_dir_all(&dest_root)?;
    if !global && !fs::canonicalize(&dest_root)?.starts_with(&workspace) {
        bail!("技能安装目录超出工作区")
    }
    let dest = dest_root.join(&meta.name);
    if dest.exists() {
        bail!("技能 {} 已安装：{}", meta.name, dest.display())
    }
    let stage = tempfile::tempdir_in(&dest_root)?;
    let staged_skill = stage.path().join(&meta.name);
    copy_tree(&source_dir, &staged_skill, &mut 0, &mut 0)?;
    parse(&staged_skill.join("SKILL.md"))?;
    fs::rename(staged_skill, &dest)?;
    Ok(Skill {
        name: meta.name,
        description: meta.description,
        dir: fs::canonicalize(dest)?,
    })
}

pub fn invocation(input: &str) -> Option<(&str, &str)> {
    let rest = input
        .strip_prefix("/skill ")
        .or_else(|| input.strip_prefix('$'))
        .or_else(|| input.strip_prefix('/'))?;
    let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    valid_name(name).then_some((name, args.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn install_and_discover_local_skill() {
        let workspace = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        fs::write(source.path().join("SKILL.md"), "---\nname: review\ndescription: Review Rust code when asked.\n---\nCheck correctness.\n").unwrap();
        fs::create_dir(source.path().join("references")).unwrap();
        fs::write(source.path().join("references/notes.md"), "notes").unwrap();
        let skill = install(workspace.path(), source.path().to_str().unwrap(), false).unwrap();
        assert_eq!(skill.name, "review");
        assert_eq!(
            discover(workspace.path())
                .unwrap()
                .iter()
                .find(|s| s.name == "review")
                .unwrap()
                .dir,
            skill.dir
        );
        assert_eq!(instructions(&skill).unwrap(), "Check correctness.");
        assert!(install(workspace.path(), source.path().to_str().unwrap(), false).is_err());
        assert_eq!(
            invocation("/skill review check this"),
            Some(("review", "check this"))
        );
        assert_eq!(
            invocation("$review check this"),
            Some(("review", "check this"))
        );
        assert_eq!(
            invocation("/review check this"),
            Some(("review", "check this"))
        );
        assert!(invocation("/home/yang/project").is_none());
        assert_eq!(
            render_instructions("Do $ARGUMENTS and $0 then $1", "alpha beta"),
            "Do alpha beta and alpha then beta"
        );
        assert_eq!(
            render_instructions("Use $ARGUMENTS[1]; keep \\$0", "alpha beta"),
            "Use beta; keep $0"
        );
        assert_eq!(
            render_instructions("Review this", "src/main.rs"),
            "Review this\n\nARGUMENTS: src/main.rs"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_bundle_files() {
        use std::os::unix::fs::symlink;
        let workspace = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        fs::write(
            source.path().join("SKILL.md"),
            "---\nname: linked\ndescription: Follow links.\n---\nInstructions",
        )
        .unwrap();
        symlink("/etc/passwd", source.path().join("secret")).unwrap();
        assert!(install(workspace.path(), source.path().to_str().unwrap(), false).is_err());
        assert!(!workspace.path().join(".agents/skills/linked").exists());
    }

    #[test]
    fn pasted_github_url_is_an_install_request() {
        assert_eq!(
            install_request("/skill https://github.com/mvanhorn/last30days-skill安装这个技能"),
            Some(("https://github.com/mvanhorn/last30days-skill".into(), false))
        );
        assert_eq!(install_request("/skill install --global https://github.com/mvanhorn/last30days-skill#skills/last30days 安装"),
            Some(("https://github.com/mvanhorn/last30days-skill#skills/last30days".into(), true)));
        assert!(install_request("/skill review this code").is_none());
    }

    #[test]
    fn repository_with_one_nested_skill_is_auto_selected() {
        let repo = tempfile::tempdir().unwrap();
        let archive = repo.path().join("repo.tar.gz");
        let file = fs::File::create(&archive).unwrap();
        let gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        let mut builder = tar::Builder::new(gz);
        let content = b"---\nname: last30days\ndescription: Research recent topics.\n---\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(
                &mut header,
                "repo-main/skills/last30days/SKILL.md",
                &content[..],
            )
            .unwrap();
        builder.finish().unwrap();
        drop(builder);
        let selected = Path::new("skills/last30days");
        assert_eq!(archive_skill_path(&archive, None).unwrap(), selected);
        assert_eq!(
            archive_skill_path(&archive, Some("skills/last30days")).unwrap(),
            selected
        );
        let dest = repo.path().join("installed");
        extract_skill_archive(&archive, selected, &dest).unwrap();
        assert_eq!(
            instructions(&Skill {
                name: "last30days".into(),
                description: String::new(),
                dir: dest
            })
            .unwrap(),
            ""
        );
    }
}
