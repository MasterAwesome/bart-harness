use std::path::{Component, Path};

use crate::history::Skill;

const MAX_BYTES: u64 = 64 * 1024;

const FILES: [&str; 2] = ["SKILL.md", "SKILLS.md"];

pub struct SkillSummary {
    pub name: String,
    pub description: Option<String>,
}

fn frontmatter(text: &str) -> Option<&str> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (start, rest) = text.split_once('\n')?;
    if start.trim_end() != "---" {
        return None;
    }
    let mut end = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return Some(&rest[..end]);
        }
        end += line.len();
    }
    None
}

fn is_block_scalar_header(value: &str) -> bool {
    let Some(mut rest) = value.strip_prefix(['|', '>']) else {
        return false;
    };
    let mut saw_chomp = false;
    let mut saw_indent = false;
    while let Some(first) = rest.chars().next() {
        if !saw_chomp && matches!(first, '-' | '+') {
            saw_chomp = true;
            rest = &rest[1..];
        } else if !saw_indent && matches!(first, '1'..='9') {
            saw_indent = true;
            rest = &rest[1..];
        } else {
            break;
        }
    }
    rest.is_empty() || (rest.starts_with([' ', '\t']) && rest.trim_start().starts_with('#'))
}

fn scalar_text(value: &str) -> Option<String> {
    let mut chars = value.chars().peekable();
    let Some(quote @ ('"' | '\'')) = chars.peek().copied() else {
        let end = value
            .match_indices('#')
            .find(|(at, _)| *at == 0 || value[..*at].ends_with([' ', '\t']))
            .map_or(value.len(), |(at, _)| at);
        return Some(value[..end].trim_end().to_owned());
    };
    chars.next();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        if c == quote {
            if quote == '\'' && chars.next_if_eq(&'\'').is_some() {
                out.push(quote);
                continue;
            }
            let tail = chars.collect::<String>();
            return (tail.is_empty()
                || (tail.starts_with([' ', '\t']) && tail.trim_start().starts_with('#')))
            .then_some(out);
        }
        if quote == '"'
            && c == '\\'
            && let Some(escaped) = chars.next_if(|c| matches!(c, '"' | '\\'))
        {
            out.push(escaped);
        } else {
            out.push(c);
        }
    }
    None
}

fn description(text: &str) -> Option<String> {
    let mut lines = frontmatter(text)?.lines();
    while let Some(line) = lines.next() {
        let Some(value) = line.strip_prefix("description:") else {
            continue;
        };
        let value = value.trim();
        let block = value.is_empty() || is_block_scalar_header(value);
        if !block && value.starts_with(['|', '>', '[', '{', '&', '*', '!', '%', '@', '`']) {
            return None;
        }
        let mut raw = if block {
            String::new()
        } else {
            value.to_owned()
        };
        for next in lines {
            if !next.is_empty() && !next.starts_with([' ', '\t']) {
                break;
            }
            let part = next.trim();
            if !part.is_empty() {
                if !raw.is_empty() {
                    raw.push(' ');
                }
                raw.push_str(part);
            }
        }
        let raw = if block { raw } else { scalar_text(&raw)? };
        let clean =
            crate::terminal_text::safe_text(&raw, crate::terminal_text::TextMode::Diagnostic);
        let line = clean.split_whitespace().collect::<Vec<_>>().join(" ");
        return (!line.is_empty()).then_some(line);
    }
    None
}

#[must_use]
pub fn skill_summaries() -> Vec<SkillSummary> {
    let Some(root) = Skill::root() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut skills: Vec<_> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.contains(char::is_whitespace))
        .filter_map(|name| load(&root, &name).ok().flatten())
        .map(|skill| SkillSummary {
            name: skill.name,
            description: description(&skill.text),
        })
        .collect();
    skills.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    skills
}

pub(super) fn swarm_command(text: &str) -> bool {
    text.split(char::is_whitespace).next() == Some("/swarm")
}

pub(super) fn resolve(text: &str, first_label: Option<&str>) -> Result<Option<Skill>, String> {
    if swarm_command(text) {
        return Ok(Some(Skill::swarm(super::prompt::SWARM.into())));
    }
    let Some(command) = text.strip_prefix('/') else {
        return Ok(None);
    };
    let command = first_label
        .filter(|label| !label.is_empty())
        .and_then(|label| command.split_once(label))
        .map_or(command, |(before, _)| before);
    let name = command.split(char::is_whitespace).next().unwrap_or("");
    let root = Skill::root().ok_or("cannot locate the home directory for skills")?;
    load(&root, name)
}

fn load(root: &Path, name: &str) -> Result<Option<Skill>, String> {
    let mut components = Path::new(name).components();
    if name == "swarm"
        || !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || name.contains(['/', '\\'])
        || name.chars().any(char::is_control)
    {
        return Ok(None);
    }
    for file in FILES {
        let path = root.join(name).join(file);
        let Some(bytes) = crate::persist::read(&path, MAX_BYTES)
            .map_err(|error| format!("cannot load skill /{name} at {}: {error}", path.display()))?
        else {
            continue;
        };
        let body =
            String::from_utf8(bytes).map_err(|_| format!("skill /{name} must be UTF-8 text"))?;
        if body.trim().is_empty() {
            return Err(format!("skill /{name} is empty"));
        }
        return Ok(Some(Skill {
            name: name.to_owned(),
            text: body.into(),
            path,
        }));
    }
    Ok(None)
}

#[cfg(test)]
mod tests;
