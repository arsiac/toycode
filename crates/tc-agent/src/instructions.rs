//! 指令分层：基础提示词、用户级与项目级 AGENTS.md。

use std::fs;
use std::path::{Path, PathBuf};

use tc_core::AgentMessage;

use crate::skills;
use tc_config::{self, Env, Profile};

/// 基础系统提示词：只固定角色与工具使用约定。
pub const BASE_SYSTEM_PROMPT: &str = "You are a coding agent. Inspect the workspace with the provided tools before changing files, and report progress concisely. Show file paths clearly when working with files.";

/// 带来源路径的指令文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceText {
    /// 指令文件绝对路径。
    pub path: PathBuf,
    /// 指令正文。
    pub text: String,
}

/// 读取用户级 AGENTS.md（XDG 配置目录下）。
pub fn load_user(profile: Profile, env: &Env) -> Option<SourceText> {
    let dir = tc_config::config_dirs(profile, env).into_iter().next()?;
    read_instruction(&dir.join("AGENTS.md"))
}

/// 从 cwd 向上逐级查找 AGENTS.md，止于文件系统根。
pub fn load_project(cwd: &Path) -> Vec<SourceText> {
    let mut sources = Vec::new();
    let mut current = Some(cwd);
    while let Some(dir) = current {
        if let Some(source) = read_instruction(&dir.join("AGENTS.md")) {
            sources.push(source);
        }
        current = dir.parent();
    }
    sources.reverse();
    sources
}

fn read_instruction(path: &Path) -> Option<SourceText> {
    let text = fs::read_to_string(path).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    Some(SourceText {
        path: path.to_path_buf(),
        text,
    })
}

/// 一次运行所需的全部指令层。
#[derive(Debug, Clone, Default)]
pub struct InstructionSet {
    user: Option<SourceText>,
    project: Vec<SourceText>,
    cwd: Option<PathBuf>,
    skills: String,
}

impl InstructionSet {
    /// 构造指令集合。
    pub fn new(
        user: Option<SourceText>,
        project: Vec<SourceText>,
        cwd: Option<PathBuf>,
        skills: String,
    ) -> Self {
        Self {
            user,
            project,
            cwd,
            skills,
        }
    }

    /// 渲染为单条系统消息文本，每段标注来源绝对路径。
    pub fn render(&self) -> String {
        let mut output = BASE_SYSTEM_PROMPT.to_owned();
        if let Some(cwd) = &self.cwd {
            output.push_str("\n\n<cwd>\n");
            output.push_str(&escape_xml(&cwd.to_string_lossy()));
            output.push_str("\n</cwd>");
        }
        if let Some(source) = &self.user {
            push_source(&mut output, source);
        }
        for source in &self.project {
            push_source(&mut output, source);
        }
        if !self.skills.is_empty() {
            output.push_str("\n\n");
            output.push_str(&self.skills);
        }
        output
    }
}

/// 构造每轮投影的常驻层：单条 System 消息。
pub fn build_layers(profile: Profile, env: &Env, tools: &[String]) -> Vec<AgentMessage> {
    let cwd = env.cwd.clone();
    let project = cwd.as_deref().map(load_project).unwrap_or_default();
    let set = InstructionSet::new(
        load_user(profile, env),
        project,
        cwd,
        skills::load_index(profile, env, tools),
    );
    vec![AgentMessage::system(set.render())]
}

/// 转义 XML 特殊字符。
pub(crate) fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn push_source(output: &mut String, source: &SourceText) {
    output.push_str("\n\n<instruction source=\"");
    output.push_str(&escape_xml(&source.path.to_string_lossy()));
    output.push_str("\">\n");
    output.push_str(source.text.trim());
    output.push_str("\n</instruction>");
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "toycode-instructions-{}-{name}",
            std::process::id()
        ))
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn user_uses_dev_config_dir() {
        let root = temp_root("user");
        let _ = fs::remove_dir_all(&root);
        write(&root.join(".dev/config/AGENTS.md"), "be concise");
        let env = Env {
            cwd: Some(root.clone()),
            ..Env::default()
        };
        let source = load_user(Profile::Dev, &env).unwrap();
        assert_eq!(source.path, root.join(".dev/config/AGENTS.md"));
        assert_eq!(source.text, "be concise");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn project_loads_every_directory_to_root() {
        let root = temp_root("all-dirs");
        let home = root.join("home");
        let project = home.join("work/project");
        let _ = fs::remove_dir_all(&root);
        write(&root.join("AGENTS.md"), "root rule");
        write(&home.join("AGENTS.md"), "home rule");
        write(&home.join("work/AGENTS.md"), "work rule");
        write(&project.join("AGENTS.md"), "project rule");
        let sources = load_project(&project);
        let texts: Vec<&str> = sources.iter().map(|source| source.text.as_str()).collect();
        assert_eq!(
            texts,
            vec!["root rule", "home rule", "work rule", "project rule"]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_instruction_is_ignored() {
        let home = temp_root("empty");
        let project = home.join("proj");
        let _ = fs::remove_dir_all(&home);
        write(&project.join("AGENTS.md"), "  \n");
        assert!(load_project(&project).is_empty());
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn user_uses_release_config_dir() {
        let root = temp_root("release");
        let _ = fs::remove_dir_all(&root);
        write(&root.join("toycode/AGENTS.md"), "release rule");
        let env = Env {
            config_dir: Some(root.clone()),
            ..Env::default()
        };
        let source = load_user(Profile::Release, &env).unwrap();
        assert_eq!(source.path, root.join("toycode/AGENTS.md"));
        assert_eq!(source.text, "release rule");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn build_layers_produces_single_system_with_sources() {
        let home = temp_root("layers");
        let project = home.join("work/project");
        let _ = fs::remove_dir_all(&home);
        write(&project.join(".dev/config/AGENTS.md"), "user rule");
        write(&project.join("AGENTS.md"), "project rule");
        write(
            &project.join(".dev/config/skills/demo/SKILL.md"),
            "---\nname: demo\ndescription: Demo skill\n---\n",
        );
        let env = Env {
            cwd: Some(project.clone()),
            ..Env::default()
        };
        let tools = vec!["read".to_owned()];
        let layers = build_layers(Profile::Dev, &env, &tools);
        assert_eq!(layers.len(), 1);
        let AgentMessage::System { text } = &layers[0] else {
            panic!("expected system layer");
        };
        assert!(text.contains("<instruction source="));
        assert!(text.contains("user rule"));
        assert!(text.contains("project rule"));
        assert!(text.contains(&format!("<cwd>\n{}\n</cwd>", project.to_string_lossy())));
        assert!(text.find("<cwd>").unwrap() < text.find("<instruction source=").unwrap());
        assert!(text.contains("<available_skills>"));
        assert!(text.contains("Use the read tool"));
        assert!(text.contains("Demo skill"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn build_layers_omits_cwd_when_missing() {
        let layers = build_layers(Profile::Release, &Env::default(), &[]);
        let AgentMessage::System { text } = &layers[0] else {
            panic!("expected system layer");
        };
        assert!(!text.contains("<cwd>"));
    }

    #[test]
    fn render_keeps_native_windows_and_unc_paths() {
        for raw in [r"C:\Users\dev\project", r"\\server\share\dir"] {
            let set =
                InstructionSet::new(None, Vec::new(), Some(PathBuf::from(raw)), String::new());
            let text = set.render();
            assert!(text.contains(&format!("<cwd>\n{raw}\n</cwd>")));
        }
    }

    #[test]
    fn render_escapes_cwd_xml() {
        let set = InstructionSet::new(
            None,
            Vec::new(),
            Some(PathBuf::from(r"C:\work\a&b<c>")),
            String::new(),
        );
        assert!(
            set.render()
                .contains("<cwd>\nC:\\work\\a&amp;b&lt;c&gt;\n</cwd>")
        );
    }

    #[cfg(windows)]
    #[test]
    fn build_layers_uses_real_current_dir_on_windows() {
        let cwd = std::env::current_dir().unwrap();
        let env = Env {
            cwd: Some(cwd.clone()),
            ..Env::default()
        };
        let layers = build_layers(Profile::Release, &env, &[]);
        let AgentMessage::System { text } = &layers[0] else {
            panic!("expected system layer");
        };
        assert!(cwd.is_absolute());
        assert!(text.contains(&format!("<cwd>\n{}\n</cwd>", cwd.to_string_lossy())));
    }

    #[cfg(windows)]
    #[test]
    fn load_project_finds_nested_instructions_on_windows() {
        let root = temp_root("windows-nested");
        let project = root.join("work/project");
        let _ = fs::remove_dir_all(&root);
        write(&root.join("AGENTS.md"), "root rule");
        write(&project.join("AGENTS.md"), "project rule");
        let sources = load_project(&project);
        assert!(sources.iter().any(|source| source.text == "root rule"));
        assert_eq!(sources.last().unwrap().text, "project rule");
        assert_eq!(sources.last().unwrap().path, project.join("AGENTS.md"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn render_marks_sources_in_order() {
        let set = InstructionSet::new(
            Some(SourceText {
                path: PathBuf::from("/cfg/AGENTS.md"),
                text: "user".to_owned(),
            }),
            vec![SourceText {
                path: PathBuf::from("/proj/AGENTS.md"),
                text: "project".to_owned(),
            }],
            None,
            "<available_skills></available_skills>".to_owned(),
        );
        let text = set.render();
        assert!(text.starts_with(BASE_SYSTEM_PROMPT));
        assert!(text.contains("<instruction source=\"/cfg/AGENTS.md\">"));
        assert!(text.contains("<instruction source=\"/proj/AGENTS.md\">"));
        assert!(text.find("/cfg").unwrap() < text.find("/proj").unwrap());
        assert!(text.contains("<available_skills>"));
    }
}
