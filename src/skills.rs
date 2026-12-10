//! Skills: `Laravel\Ai\Skills\Skill` and the `LoadSkill` tool that loads their instructions and
//! bundled files on demand.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::schema::{JsonSchema, Properties};
use crate::tools::{Request, Tool};

const MAX_BYTES: u64 = 256 * 1024;

/// A skill: a name, a description the model reads, instructions loaded on demand, and bundled
/// files: `Skill`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// The name.
    pub name: String,
    /// What it's for.
    pub description: String,
    /// The instructions.
    pub instructions: String,
    /// Bundled files by path, given inline.
    pub files: BTreeMap<String, String>,
    /// The skill's directory, for its files on disk.
    pub path: Option<PathBuf>,
}

impl Skill {
    /// A skill given in code.
    pub fn new(name: impl Into<String>, description: impl Into<String>, instructions: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            instructions: instructions.into(),
            files: BTreeMap::new(),
            path: None,
        }
    }

    /// Files bundled with the skill, by path.
    #[must_use]
    pub fn with_files<K: Into<String>, V: Into<String>>(mut self, files: impl IntoIterator<Item = (K, V)>) -> Self {
        self.files = files
            .into_iter()
            .map(|(path, contents)| (path.into(), contents.into()))
            .collect();
        self
    }

    /// The skill in a directory's `SKILL.md`: YAML front matter with a `description` (and an
    /// optional `name`, the directory's name otherwise), then the instructions:
    /// `Skill::fromDirectory()`. `None` without the file, the front matter or a description.
    ///
    /// # Errors
    ///
    /// Fails when the front matter isn't valid YAML.
    pub fn from_directory(directory: impl AsRef<Path>) -> laravel::Result<Option<Self>> {
        let directory = directory.as_ref();
        let file = directory.join("SKILL.md");
        let Ok(contents) = std::fs::read_to_string(&file) else {
            return Ok(None);
        };
        let Some((front, body)) = split_front_matter(&contents) else {
            return Ok(None);
        };
        let front: serde_yaml::Value = serde_yaml::from_str(front)
            .map_err(|error| laravel::Error::msg(format!("{error} in {}", file.display())))?;
        let Some(description) = front
            .get("description")
            .and_then(serde_yaml::Value::as_str)
            .filter(|text| !text.trim().is_empty())
        else {
            return Ok(None);
        };
        let name = match front.get("name") {
            Some(serde_yaml::Value::String(name)) if !name.trim().is_empty() => name.clone(),
            Some(serde_yaml::Value::Number(number)) => number.to_string(),
            Some(serde_yaml::Value::Bool(flag)) if *flag => "1".to_owned(),
            _ => directory
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        Ok(Some(Self {
            name,
            description: description.to_owned(),
            instructions: body.trim().to_owned(),
            files: BTreeMap::new(),
            path: Some(directory.to_path_buf()),
        }))
    }
}

/// `/\A---\R(.*?)\R---\R?(.*)\z/s`.
fn split_front_matter(contents: &str) -> Option<(&str, &str)> {
    let rest = contents
        .strip_prefix("---\r\n")
        .or_else(|| contents.strip_prefix("---\n"))
        .or_else(|| contents.strip_prefix("---\r"))?;
    let mut search = 0;
    while let Some(found) = rest[search..].find("---") {
        let start = search + found;
        let before = &rest[..start];
        let line_break = if before.ends_with("\r\n") {
            Some(2)
        } else if before.ends_with('\n') || before.ends_with('\r') {
            Some(1)
        } else {
            None
        };
        if let Some(width) = line_break {
            let front = &rest[..start - width];
            let mut body = &rest[start + 3..];
            body = body
                .strip_prefix("\r\n")
                .or_else(|| body.strip_prefix('\n'))
                .or_else(|| body.strip_prefix('\r'))
                .unwrap_or(body);
            return Some((front, body));
        }
        search = start + 3;
    }
    None
}

/// Where a [`LoadSkill`] finds skills: a skill, a directory of skill directories, or a function
/// that returns skills.
#[derive(Clone)]
pub enum SkillSource {
    /// A skill.
    Skill(Box<Skill>),
    /// A directory whose subdirectories each hold a `SKILL.md`.
    Directory(PathBuf),
    /// A function returning skills.
    Using(Arc<dyn Fn() -> Vec<Skill> + Send + Sync>),
}

impl std::fmt::Debug for SkillSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Skill(skill) => formatter.debug_tuple("Skill").field(&skill.name).finish(),
            Self::Directory(path) => formatter.debug_tuple("Directory").field(path).finish(),
            Self::Using(_) => formatter.write_str("Using(..)"),
        }
    }
}

impl From<Skill> for SkillSource {
    fn from(skill: Skill) -> Self {
        Self::Skill(Box::new(skill))
    }
}

impl From<PathBuf> for SkillSource {
    fn from(path: PathBuf) -> Self {
        Self::Directory(path)
    }
}

impl From<&str> for SkillSource {
    fn from(path: &str) -> Self {
        Self::Directory(PathBuf::from(path))
    }
}

/// The tool that loads skills: `LoadSkill`. Without sources it reads `resources/skills`.
#[derive(Debug, Clone, Default)]
pub struct LoadSkill {
    sources: Vec<SkillSource>,
    skills: Arc<OnceLock<BTreeMap<String, Skill>>>,
}

impl LoadSkill {
    /// The tool with these sources.
    pub fn new<S: Into<SkillSource>>(sources: impl IntoIterator<Item = S>) -> Self {
        Self {
            sources: sources.into_iter().map(Into::into).collect(),
            skills: Arc::new(OnceLock::new()),
        }
    }

    /// `withSkills()`: the default directory (or the sources given) and more.
    #[must_use]
    pub fn with_skills(&self, sources: Vec<SkillSource>) -> Self {
        let mut all = if self.sources.is_empty() {
            vec![default_directory()]
        } else {
            self.sources.clone()
        };
        all.extend(sources);
        Self::new(all)
    }

    /// The skills by name; a later source replaces an earlier skill of the same name: `skills()`.
    pub fn skills(&self) -> &BTreeMap<String, Skill> {
        self.skills.get_or_init(|| {
            let sources = if self.sources.is_empty() {
                vec![default_directory()]
            } else {
                self.sources.clone()
            };
            let mut found: Vec<Skill> = Vec::new();
            for source in sources {
                match source {
                    SkillSource::Skill(skill) => found.push(*skill),
                    SkillSource::Using(build) => found.extend(build()),
                    SkillSource::Directory(directory) => found.extend(discover(&directory)),
                }
            }
            // `->reverse()->keyBy('name')`: the first of each name wins after reversing, so the
            // last source given.
            let mut skills = BTreeMap::new();
            for skill in found.into_iter().rev() {
                skills.entry(skill.name.clone()).or_insert(skill);
            }
            skills
        })
    }

    fn instructions(skill: &Skill) -> String {
        let resources = resources(skill);
        let resources = if resources.is_empty() {
            String::new()
        } else {
            format!(
                "\n\n<skill_resources>\n{}\n</skill_resources>\nRead one of these files by calling this tool again with the skill name and the file's path.",
                resources.join("\n")
            )
        };
        format!(
            "<skill_content name=\"{}\">\n{}{resources}\n</skill_content>",
            skill.name, skill.instructions
        )
    }

    fn resource(skill: &Skill, path: &str) -> String {
        let contents: Option<Vec<u8>> = match skill.files.get(path) {
            Some(contents) => Some(contents.clone().into_bytes()),
            None => read(skill, path),
        };
        match contents {
            None => format!("File [{path}] is not bundled with skill [{}].", skill.name),
            Some(bytes) if bytes.len() as u64 > MAX_BYTES => format!("File [{path}] is too large to read inline."),
            Some(bytes) => match String::from_utf8(bytes) {
                Ok(text) => text,
                Err(_) => format!("File [{path}] appears to be binary and cannot be read as text."),
            },
        }
    }
}

fn default_directory() -> SkillSource {
    SkillSource::Directory(laravel::config().app.base_path.join("resources").join("skills"))
}

/// `discover()`: the skills in a directory's subdirectories.
fn discover(directory: &Path) -> Vec<Skill> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut directories: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.join("SKILL.md").is_file())
        .collect();
    directories.sort();
    directories
        .iter()
        .filter_map(|path| match Skill::from_directory(path) {
            Ok(skill) => skill,
            Err(error) => {
                tracing::warn!(target: "laravel_ai", "{error}");
                None
            }
        })
        .collect()
}

/// `read()`: a file inside the skill's directory, never outside it.
fn read(skill: &Skill, path: &str) -> Option<Vec<u8>> {
    let directory = std::fs::canonicalize(skill.path.as_ref()?).ok()?;
    let file = std::fs::canonicalize(directory.join(path)).ok()?;
    if !file.is_file() || !file.starts_with(&directory) || file == directory {
        return None;
    }
    use std::io::Read;
    let mut contents = Vec::new();
    std::fs::File::open(&file)
        .ok()?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut contents)
        .ok()?;
    Some(contents)
}

/// `resources()`: the bundled files' paths.
fn resources(skill: &Skill) -> Vec<String> {
    if !skill.files.is_empty() {
        return skill.files.keys().cloned().collect();
    }
    let Some(directory) = skill.path.as_ref().filter(|path| path.is_dir()) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    let mut pending = vec![directory.clone()];
    while let Some(current) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if let Ok(relative) = path.strip_prefix(directory) {
                let relative = relative.to_string_lossy().replace('\\', "/");
                if relative != "SKILL.md" {
                    paths.push(relative);
                }
            }
        }
    }
    paths.sort();
    paths
}

impl Tool for LoadSkill {
    fn name(&self) -> String {
        "LoadSkill".to_owned()
    }

    fn description(&self) -> String {
        let mut lines = vec![
            "Load a skill's instructions before performing a task matching the skill's description. Pass a path to read one of the skill's bundled files instead.\n\nAvailable skills:".to_owned(),
        ];
        for skill in self.skills().values() {
            lines.push(format!(
                "- {}: {}",
                skill.name,
                skill.description.split_whitespace().collect::<Vec<_>>().join(" ")
            ));
        }
        lines.join("\n")
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let name = request.string("name").unwrap_or_default().to_owned();
        let Some(skill) = self.skills().get(&name) else {
            return Ok(format!("Skill [{name}] does not exist."));
        };
        Ok(match request.string("path").filter(|path| !path.trim().is_empty()) {
            Some(path) => Self::resource(skill, path),
            None => Self::instructions(skill),
        })
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        let mut name = schema.string().description("The name of the skill to load.").required();
        let names: Vec<String> = self.skills().keys().cloned().collect();
        if !names.is_empty() {
            name = name.enum_values(names);
        }
        vec![
            ("name".into(), name),
            (
                "path".into(),
                schema
                    .string()
                    .description("A bundled file path listed by the skill, read instead of the skill's instructions."),
            ),
        ]
    }
}

/// `LoadSkill::mergeInto()`: the agent's skills added to its tools, or merged into a `LoadSkill`
/// it already has.
pub(crate) fn merge_into(tools: &mut crate::tools::Tools, skills: Vec<SkillSource>, agent: &str) {
    if skills.is_empty() {
        return;
    }
    if tools.merge_skills(&skills) {
        tracing::warn!(target: "laravel_ai", "Agent [{agent}] declares both skills and a LoadSkill tool; its skills were merged into that tool.");
        return;
    }
    tools.add(LoadSkill::new(skills));
}
