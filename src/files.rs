//! Attach only local text files explicitly named by the user; never execute files.
use anyhow::{bail, Context, Result};
use serde_json::json;
use std::{fs::File, io::Read, path::PathBuf};

const MAX_FILE: u64 = 256 * 1024;
const MAX_TOTAL: usize = 512 * 1024;

pub async fn prepare(prompt: String) -> Result<(String, usize)> {
    tokio::task::spawn_blocking(move || prepare_sync(&prompt)).await?
}

pub fn mentioned_paths(prompt: &str) -> Vec<PathBuf> {
    paths(prompt)
        .into_iter()
        .map(|p| PathBuf::from(expand_home(&p)))
        .collect()
}

fn paths(prompt: &str) -> Vec<String> {
    let mut paths = Vec::new();
    // /read provides an unambiguous way to include paths containing spaces.
    if let Some(rest) = prompt.strip_prefix("/read ") {
        let rest = rest.trim_start();
        if let Some(quote @ ('\'' | '"')) = rest.chars().next() {
            if let Some(end) = rest[1..].find(quote) {
                return vec![rest[1..end + 1].to_owned()];
            }
            return vec![rest[1..].to_owned()];
        }
        let token = rest.split_whitespace().next().unwrap_or("");
        if PathBuf::from(expand_home(token)).is_file() {
            return vec![token.to_owned()];
        }
        for (end, _) in token.char_indices().rev() {
            let candidate = &token[..end];
            if !candidate.is_empty() && PathBuf::from(expand_home(candidate)).is_file() {
                return vec![candidate.to_owned()];
            }
        }
        return vec![token.to_owned()];
    }
    let chars: Vec<(usize, char)> = prompt.char_indices().collect();
    let mut index = 0;
    while index < chars.len() {
        let (start, ch) = chars[index];
        let previous = index.checked_sub(1).map(|i| chars[i].1);
        let valid_boundary = previous.is_none_or(|c| {
            !c.is_ascii_alphanumeric() && !matches!(c, '/' | ':' | '.' | '_' | '-')
        });
        let rest = &prompt[start..];
        if valid_boundary
            && (ch == '/'
                || rest.starts_with("./")
                || rest.starts_with("../")
                || rest.starts_with("~/"))
        {
            let mut end_index = index;
            while end_index < chars.len()
                && !chars[end_index].1.is_whitespace()
                && !matches!(
                    chars[end_index].1,
                    '\'' | '"'
                        | '`'
                        | '，'
                        | '。'
                        | '：'
                        | '；'
                        | '、'
                        | '（'
                        | '）'
                        | '('
                        | ')'
                        | '<'
                        | '>'
                )
            {
                end_index += 1;
            }
            let end = chars.get(end_index).map_or(prompt.len(), |p| p.0);
            let token = prompt[start..end].trim_end_matches([',', ';', '!', '?']);
            // Chinese instructions can immediately follow a file or directory path.
            let mut candidate = token;
            if !PathBuf::from(expand_home(token)).exists() {
                for (offset, c) in token.char_indices().rev() {
                    if !c.is_ascii() && PathBuf::from(expand_home(&token[..offset])).exists() {
                        candidate = &token[..offset];
                        break;
                    }
                }
            }
            if !paths.iter().any(|p| p == candidate) {
                paths.push(candidate.to_owned());
            }
            index = end_index;
        } else {
            index += 1;
        }
    }
    paths
}

pub fn expand_home(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(rest)
                .to_string_lossy()
                .into_owned();
        }
    }
    path.to_owned()
}

fn prepare_sync(prompt: &str) -> Result<(String, usize)> {
    let mut attachments = Vec::new();
    let mut total = 0;
    let paths = paths(prompt);
    if paths.len() > 8 {
        bail!("一次最多读取 8 个文件");
    }
    for path in paths {
        if path.len() > 4096 {
            bail!("文件路径过长");
        }
        let resolved = PathBuf::from(expand_home(&path));
        let metadata = resolved
            .metadata()
            .with_context(|| format!("无法读取文件 {path}"))?;
        if !metadata.is_file() {
            bail!("{path} 不是普通文件；暂不支持目录或设备");
        }
        if metadata.len() > MAX_FILE {
            bail!("{path} 超过 256 KiB，请缩小文件");
        }
        let file = File::open(&resolved).with_context(|| format!("无法打开 {path}"))?;
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("读取 {path} 失败"))?;
        total += bytes.len();
        if bytes.len() as u64 > MAX_FILE || total > MAX_TOTAL {
            bail!("文件超过大小限制：单文件 256 KiB，合计 512 KiB");
        }
        if bytes.contains(&0) {
            bail!("{path} 是二进制文件，当前只支持 UTF-8 文本");
        }
        let content =
            String::from_utf8(bytes).with_context(|| format!("{path} 不是 UTF-8 文本"))?;
        attachments.push(json!({"path":path,"content":content}));
    }
    let count = attachments.len();
    if count == 0 {
        return Ok((prompt.to_owned(), 0));
    }
    Ok((
        format!(
            "{prompt}\n\n以下是客户端实际读取的本地文件（JSON，content 为原始文本）：\n{}",
            serde_json::to_string(&attachments)?
        ),
        count,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn attaches_file_with_adjacent_chinese_and_deduplicates() {
        let path = std::env::temp_dir().join(format!("r-agent-read-{}.py", std::process::id()));
        std::fs::write(&path, "print('你好')\n").unwrap();
        let prompt = format!(
            "你好，读一下{}读一下这个文件 和 {}",
            path.display(),
            path.display()
        );
        let (prepared, count) = prepare_sync(&prompt).unwrap();
        assert_eq!(count, 1);
        assert!(prepared.contains("print('你好')"));
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn urls_and_normal_prompts_do_not_read_files() {
        assert_eq!(
            paths("访问 http://localhost/api https://example.org/x"),
            Vec::<String>::new()
        );
        assert_eq!(prepare_sync("你好").unwrap(), ("你好".into(), 0));
        assert!(prepare_sync("/does-not-exist-r-agent-test.py").is_err());
        assert!(prepare_sync("/tmp").is_err());
    }
    #[test]
    fn read_command_separates_file_from_following_question() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("3.py");
        std::fs::write(&file, "branch = 'left'\n").unwrap();
        for prompt in [
            format!("/read {}是怎么做到的选择branch", file.display()),
            format!("/read \"{}\"是怎么做到的选择branch", file.display()),
            format!("/read {} 是怎么做到的选择branch", file.display()),
        ] {
            let (prepared, count) = prepare_sync(&prompt).unwrap();
            assert_eq!(count, 1);
            assert!(prepared.contains("branch = 'left'"));
            assert!(prepared.contains("是怎么做到的选择branch"));
        }
    }

    #[test]
    fn recognizes_directory_before_adjacent_chinese() {
        let dir = tempfile::tempdir().unwrap();
        let prompt = format!("{}读取这里的文件, 说说在干啥", dir.path().display());
        assert_eq!(mentioned_paths(&prompt), vec![dir.path().to_path_buf()]);
    }
}
