//! Skills 索引：启动时只暴露目录，完整内容由模型按需读取。

use std::fs;
use std::path::PathBuf;

use tracing::warn;

use crate::instructions::escape_xml;
use tc_config::{self, Env, Profile};

/// 返回 skills 根目录：dev 用工作区配置目录，release 用 XDG 配置目录。
pub fn skills_dir(profile: Profile, env: &Env) -> Option<PathBuf> {
    Some(
        tc_config::config_dirs(profile, env)
            .into_iter()
            .next()?
            .join("skills"),
    )
}

/// 根据当前可见工具选择读取 SKILL.md 的指引文案。
fn read_guidance(tools: &[String]) -> &'static str {
    let has = |name: &str| tools.iter().any(|tool| tool == name);
    if has("read") {
        "Use the read tool to load a skill's file when the task matches its description."
    } else if has("bash") && has("powershell") {
        "Use bash or PowerShell to load a skill's file when the task matches its description."
    } else if has("bash") {
        "Use bash to load a skill's file when the task matches its description."
    } else if has("powershell") {
        "Use PowerShell to load a skill's file when the task matches its description."
    } else {
        "Load a skill's file when the task matches its description."
    }
}

/// 扫描 skills 目录并渲染 available_skills 索引，空目录返回空串。
pub fn load_index(profile: Profile, env: &Env, tools: &[String]) -> String {
    let Some(root) = skills_dir(profile, env) else {
        return String::new();
    };
    let Ok(entries) = fs::read_dir(&root) else {
        return String::new();
    };
    let mut skills = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path().join("SKILL.md");
        if !path.is_file() {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Some((name, description)) = parse_frontmatter(&text) else {
            warn!(path = %path.display(), "failed to parse SKILL.md frontmatter");
            continue;
        };
        skills.push((name, description, path));
    }
    skills.sort_by(|left, right| left.0.cmp(&right.0));
    if skills.is_empty() {
        return String::new();
    }
    let mut output =
        String::from("The following skills provide specialized instructions for specific tasks.\n");
    output.push_str(read_guidance(tools));
    output.push_str(
        "\nResolve relative paths against the skill's directory (parent of SKILL.md). Use absolute paths in tool calls.\n\n<available_skills>",
    );
    for (name, description, path) in skills {
        output.push_str("\n<skill>\n<name>");
        output.push_str(&escape_xml(&name));
        output.push_str("</name>\n<description>");
        output.push_str(&escape_xml(&description));
        output.push_str("</description>\n<location>");
        output.push_str(&escape_xml(&path.to_string_lossy()));
        output.push_str("</location>\n</skill>");
    }
    output.push_str("\n</available_skills>");
    output
}

fn parse_frontmatter(text: &str) -> Option<(String, String)> {
    let body = text.strip_prefix("---")?;
    let end = body.find("\n---")?;
    let mut name = None;
    let mut description = None;
    for line in body[..end].lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches(['"', '\'']).to_owned();
        match key.trim() {
            "name" => name = Some(value),
            "description" => description = Some(value),
            _ => {}
        }
    }
    Some((name?, description?))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("toycode-skills-{}-{name}", std::process::id()))
    }

    fn write(path: &std::path::Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn tools(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn index_renders_skills_sorted_by_name() {
        let root = temp_root("index");
        let _ = fs::remove_dir_all(&root);
        write(
            &root.join(".dev/config/skills/alpha/SKILL.md"),
            "---\nname: alpha\ndescription: Do alpha things\n---\n# Alpha",
        );
        write(
            &root.join(".dev/config/skills/beta/SKILL.md"),
            "---\nname: beta\ndescription: Do beta things\n---\n",
        );
        let env = Env {
            cwd: Some(root.clone()),
            ..Env::default()
        };
        let index = load_index(Profile::Dev, &env, &tools(&["read"]));
        assert!(index.starts_with(
            "The following skills provide specialized instructions for specific tasks."
        ));
        assert!(index.contains("Use the read tool to load a skill's file"));
        assert!(index.contains("Resolve relative paths against the skill's directory"));
        assert!(index.contains("<available_skills>"));
        assert!(index.contains("<name>alpha</name>"));
        assert!(index.contains("<description>Do alpha things</description>"));
        assert!(index.contains("<location>"));
        assert!(index.find("alpha").unwrap() < index.find("beta").unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_skills_dir_returns_empty() {
        let root = temp_root("empty");
        let _ = fs::remove_dir_all(&root);
        let env = Env {
            cwd: Some(root.clone()),
            ..Env::default()
        };
        assert_eq!(load_index(Profile::Dev, &env, &tools(&["read"])), "");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn guidance_follows_enabled_tools() {
        assert!(read_guidance(&tools(&["read", "bash"])).starts_with("Use the read tool"));
        assert!(read_guidance(&tools(&["bash"])).contains("Use bash to load"));
        assert!(read_guidance(&tools(&["powershell"])).contains("Use PowerShell to load"));
        assert!(read_guidance(&tools(&["bash", "powershell"])).contains("Use bash or PowerShell"));
        assert_eq!(
            read_guidance(&tools(&[])),
            "Load a skill's file when the task matches its description."
        );
    }

    #[test]
    fn skills_dir_uses_release_config_dir() {
        let root = temp_root("release-dir");
        let env = Env {
            config_dir: Some(root.clone()),
            ..Env::default()
        };
        assert_eq!(
            skills_dir(Profile::Release, &env),
            Some(root.join("toycode/skills"))
        );
    }

    #[test]
    fn skills_dir_returns_none_without_config_dir() {
        let env = Env::default();
        assert_eq!(skills_dir(Profile::Dev, &env), None);
        assert_eq!(skills_dir(Profile::Release, &env), None);
    }

    #[test]
    fn bad_frontmatter_is_skipped() {
        let root = temp_root("bad");
        let _ = fs::remove_dir_all(&root);
        write(
            &root.join(".dev/config/skills/bad/SKILL.md"),
            "no frontmatter here",
        );
        let env = Env {
            cwd: Some(root.clone()),
            ..Env::default()
        };
        assert_eq!(load_index(Profile::Dev, &env, &tools(&["read"])), "");
        let _ = fs::remove_dir_all(&root);
    }
}
