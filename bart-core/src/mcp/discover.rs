use std::{collections::HashMap, fmt::Write as _};

use super::{Connection, Registry, State, Status, Tool, first_line, ready, time};

const START_GRACE: std::time::Duration = std::time::Duration::from_secs(3);
const SEARCH_LIMIT: usize = 15;
const AUTO_BROWSE_MAX: usize = 25;

enum Find<'a> {
    Servers,
    Browse(&'a str),
    Tool(&'a str, &'a str),
    Search {
        server: Option<&'a str>,
        query: &'a str,
    },
}

impl<'a> Find<'a> {
    fn parse(scope: Option<&'a str>, query: Option<&'a str>) -> Result<Self, String> {
        if let Some((server, tool)) = scope.and_then(|scope| scope.split_once('/')) {
            return if server.is_empty() || tool.is_empty() || query.is_some() {
                Err("use mcp.find(\"server/tool\") without a query for exact lookup".into())
            } else {
                Ok(Self::Tool(server, tool))
            };
        }
        match (scope, query.map(str::trim)) {
            (_, Some("")) => Err("MCP search query must not be empty; omit it to browse".into()),
            (server, Some(query)) => Ok(Self::Search { server, query }),
            (Some(server), None) if server.trim().is_empty() => Ok(Self::Servers),
            (Some(server), None) => Ok(Self::Browse(server)),
            (None, None) => Ok(Self::Servers),
        }
    }
}

impl Registry {
    pub async fn find(&self, scope: Option<&str>, query: Option<&str>) -> Result<String, String> {
        match Find::parse(scope, query)? {
            Find::Servers => Ok(self.inventory()),
            Find::Browse(server) => self.browse(server).await,
            Find::Tool(server, tool) => {
                let connection = self.connection(server).await?;
                Ok(contract(
                    server,
                    &connection,
                    super::find(&connection, server, tool)?,
                ))
            }
            Find::Search {
                server: Some(server),
                query,
            } => {
                let connection = self.connection(server).await?;
                Ok(search(&[(server.to_owned(), connection)], query, false))
            }
            Find::Search {
                server: None,
                query,
            } => Ok(self.search_all(query).await),
        }
    }

    async fn search_all(&self, query: &str) -> String {
        let statuses = self.statuses();
        let deadline = time::Instant::now() + START_GRACE;
        let deadline = self
            .discovery
            .map_or(deadline, |initial| initial.min(deadline));
        for (_, status) in &statuses {
            if matches!(*status.borrow(), Status::Starting) {
                let _ = time::timeout_at(deadline, ready(status.clone())).await;
            }
        }
        let (mut available, mut starting, mut unavailable) = (Vec::new(), Vec::new(), Vec::new());
        for (name, status) in statuses {
            match &*status.borrow() {
                Status::Ready(connection) => available.push((name, super::Arc::clone(connection))),
                Status::Starting => starting.push(name),
                Status::Disabled(_) | Status::Failed(_) => unavailable.push(name),
            }
        }
        let mut output = search(&available, query, true);
        for (reason, names) in [("still starting", starting), ("unavailable", unavailable)] {
            if !names.is_empty() {
                let _ = write!(output, "\n{reason}, not searched: {}", names.join(", "));
            }
        }
        output
    }

    pub(super) async fn browse(&self, server: &str) -> Result<String, String> {
        let connection = self.connection(server).await?;
        Ok(browse(server, &connection))
    }

    fn inventory(&self) -> String {
        let lines: Vec<_> = self
            .states()
            .into_iter()
            .map(|(name, state)| {
                let (status, detail) = match state {
                    State::Starting => ("starting", String::new()),
                    State::Ready { about, .. } => ("ready", about),
                    State::Failed(error) => (
                        "failed",
                        super::first_line(&error).unwrap_or_default().to_owned(),
                    ),
                    State::Disabled(reason) => ("disabled", reason),
                };
                format!("{name} — {status}{}", suffix(&detail))
            })
            .collect();
        if lines.is_empty() {
            "no MCP servers configured".into()
        } else {
            lines.join("\n")
        }
    }
}

fn suffix(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!(" — {text}")
    }
}

fn browse(server: &str, connection: &Connection) -> String {
    if connection.catalog.tools.is_empty() {
        return format!("{server} has no tools");
    }
    let mut tools: Vec<_> = connection.catalog.tools.iter().collect();
    tools.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    tools
        .into_iter()
        .map(|tool| line(server, tool))
        .collect::<Vec<_>>()
        .join("\n")
}

fn line(server: &str, tool: &Tool) -> String {
    let target = serde_json::Value::String(format!("{server}/{}", tool.name));
    let args = super::schema::summary(&tool.input_schema).unwrap_or_else(|| "...".into());
    let ret = tool
        .output_schema
        .as_ref()
        .and_then(|schema| super::schema::summary(schema))
        .map_or_else(String::new, |ret| format!(" -> {ret}"));
    let description = tool
        .description
        .as_deref()
        .and_then(first_line)
        .unwrap_or_default();
    format!(
        "mcp({target}, {args}){ret}{}",
        suffix(&crate::terminal_text::printable(description, &[]))
    )
}

fn contract(server: &str, connection: &Connection, tool: &Tool) -> String {
    let target = serde_json::Value::String(format!("{server}/{}", tool.name));
    let mut rules = String::new();
    let (args_head, args_tail) = super::schema::render_args(&tool.input_schema, &mut rules);
    let ret = tool
        .output_schema
        .as_ref()
        .map(|schema| super::schema::render_return(schema, &mut rules));
    let header = match &ret {
        Some((head, _)) => format!("mcp({target}, {args_head}) -> {head}"),
        None => format!("mcp({target}, {args_head})"),
    };
    let mut text = String::new();
    write_prose(&mut text, &header);
    if let Some(stripped) = text.strip_prefix('\n') {
        text = stripped.to_owned();
    }
    if let Some(description) = &tool.description {
        let cleaned = clean_prose(description);
        if !cleaned.is_empty() {
            write_prose(&mut text, &cleaned);
        }
    }
    if let Some(tail) = args_tail.strip_prefix('\n') {
        write_prose(&mut text, tail);
    }
    if let Some((_, defs)) = &ret
        && let Some(defs) = defs.strip_prefix('\n')
    {
        write_prose(&mut text, defs);
    }
    if let Some(rules) = rules.strip_prefix('\n') {
        write_prose(&mut text, rules);
    }
    if let Some(guidance) = &connection.guidance {
        text.push_str("\nserver-provided guidance:");
        write_prose(&mut text, guidance);
    }
    text
}

fn clean_prose(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let Some(first) = lines.iter().position(|line| !line.is_empty()) else {
        return String::new();
    };
    let last = lines
        .iter()
        .rposition(|line| !line.is_empty())
        .unwrap_or(first);
    let body = &lines[first..=last];
    let margin = body[1..]
        .iter()
        .filter(|line| !line.is_empty())
        .map(|line| line.len() - line.trim_start_matches([' ', '\t']).len())
        .min()
        .unwrap_or(0);
    let mut out = String::new();
    let mut blank = false;
    for (index, line) in body.iter().enumerate() {
        let stripped = if index == 0 {
            line.trim_start()
        } else if line.is_empty() {
            ""
        } else {
            &line[margin.min(line.len())..]
        };
        if stripped.is_empty() {
            if !blank {
                out.push('\n');
                blank = true;
            }
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(stripped);
        blank = false;
    }
    out
}

fn write_prose(output: &mut String, text: &str) {
    use crate::terminal_text::{TextMode, safe_text};
    for line in text.lines() {
        output.push('\n');
        if line.trim_start().starts_with(['<', '[']) || line.trim() == "---" {
            output.push_str("> ");
        }
        output.push_str(&safe_text(line, TextMode::Consent));
    }
}

#[derive(Default)]
pub(super) struct Terms {
    counts: HashMap<String, usize>,
    len: usize,
}

impl Terms {
    fn tool(tool: &Tool) -> Self {
        let mut terms = Self::default();
        terms.add(&tool.name);
        if let Some(description) = &tool.description {
            terms.add(description);
        }
        input_words(&tool.input_schema, &mut terms);
        terms
    }

    fn count(&self, term: &str) -> usize {
        self.counts.get(term).copied().unwrap_or_default()
    }

    fn add(&mut self, text: &str) {
        let mut insert = |token: &str| {
            let token = token.to_lowercase();
            if !matches!(
                token.as_str(),
                "a" | "an"
                    | "the"
                    | "to"
                    | "for"
                    | "of"
                    | "and"
                    | "or"
                    | "in"
                    | "with"
                    | "is"
                    | "it"
                    | "on"
                    | "by"
            ) {
                *self.counts.entry(token).or_default() += 1;
                self.len += 1;
            }
        };
        let mut start = None;
        let mut previous = None::<char>;
        let mut chars = text.char_indices().peekable();
        while let Some((index, ch)) = chars.next() {
            if ch.is_alphanumeric() {
                let boundary = ch.is_uppercase()
                    && previous.is_some_and(|p| {
                        p.is_lowercase()
                            || p.is_numeric()
                            || (p.is_uppercase()
                                && chars.peek().is_some_and(|(_, n)| n.is_lowercase()))
                    });
                if boundary && let Some(from) = start.replace(index) {
                    insert(&text[from..index]);
                } else if start.is_none() {
                    start = Some(index);
                }
                previous = Some(ch);
            } else {
                if let Some(from) = start.take() {
                    insert(&text[from..index]);
                }
                previous = None;
            }
        }
        if let Some(from) = start {
            insert(&text[from..]);
        }
    }
}

fn input_words(schema: &serde_json::Map<String, serde_json::Value>, terms: &mut Terms) {
    super::schema::walk(schema, &mut |node| {
        if let Some(description) = node.get("description").and_then(serde_json::Value::as_str) {
            terms.add(description);
        }
        if let Some(properties) = node
            .get("properties")
            .and_then(serde_json::Value::as_object)
        {
            for name in properties.keys() {
                terms.add(name);
            }
        }
    });
}

fn search(
    available: &[(String, super::Arc<Connection>)],
    query: &str,
    include_alias: bool,
) -> String {
    let mut q = Terms::default();
    q.add(query);
    let mut words: Vec<_> = q.counts.keys().collect();
    words.sort_unstable();
    let aliases: Vec<_> = available
        .iter()
        .map(|(server, _)| {
            let mut terms = Terms::default();
            if include_alias {
                terms.add(server);
            }
            terms
        })
        .collect();
    let docs: Vec<_> = available
        .iter()
        .zip(&aliases)
        .flat_map(|((server, connection), alias)| {
            let catalog = &connection.catalog;
            let index = catalog
                .search
                .get_or_init(|| catalog.tools.iter().map(Terms::tool).collect());
            catalog
                .tools
                .iter()
                .zip(index)
                .map(move |(tool, terms)| (server, tool, terms, alias))
        })
        .collect();
    let n = docs.len() as f64;
    let average =
        (docs.iter().map(|doc| doc.2.len + doc.3.len).sum::<usize>() as f64 / n.max(1.0)).max(1.0);
    let idfs: Vec<_> = words
        .into_iter()
        .map(|term| {
            let df = docs
                .iter()
                .filter(|doc| doc.2.count(term) != 0 || doc.3.count(term) != 0)
                .count() as f64;
            (term, ((n - df + 0.5) / (df + 0.5)).ln_1p())
        })
        .collect();
    let query_name = query.to_lowercase();
    let mut matches: Vec<_> = docs
        .iter()
        .copied()
        .filter_map(|(server, tool, terms, alias)| {
            let exact = tool.name.to_lowercase() == query_name;
            let norm = 1.2 * (0.25 + 0.75 * (terms.len + alias.len) as f64 / average);
            let score: f64 = idfs
                .iter()
                .map(|(term, idf)| {
                    let tf = (terms.count(term) + alias.count(term)) as f64;
                    idf * 2.2 * tf / (tf + norm)
                })
                .sum();
            (exact || score > 0.0).then_some((exact, score, server, tool))
        })
        .collect();
    matches.sort_unstable_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| (a.2, &a.3.name).cmp(&(b.2, &b.3.name)))
    });
    if matches.is_empty() {
        if !docs.is_empty() && docs.len() <= AUTO_BROWSE_MAX {
            let mut all: Vec<_> = docs.iter().map(|doc| (doc.0, doc.1)).collect();
            all.sort_unstable_by(|a, b| (a.0, &a.1.name).cmp(&(b.0, &b.1.name)));
            let mut text = "no matching tools — available tools:".to_owned();
            for (server, tool) in all {
                let _ = write!(text, "\n{}", line(server, tool));
            }
            return text;
        }
        return "no matching tools".into();
    }
    let mut text = matches
        .iter()
        .take(SEARCH_LIMIT)
        .map(|(_, _, server, tool)| line(server, tool))
        .collect::<Vec<_>>()
        .join("\n");
    let omitted = matches.len().saturating_sub(SEARCH_LIMIT);
    if omitted > 0 {
        let _ = write!(text, "\n{omitted} more matches; narrow the query.");
    } else {
        let remaining = docs.len().saturating_sub(matches.len());
        if remaining > 0 && docs.len() <= AUTO_BROWSE_MAX {
            let hint = match available {
                [(server, _)] => format!(
                    "mcp.find({}) lists all {}",
                    serde_json::Value::String(server.clone()),
                    docs.len()
                ),
                _ => format!("{} tools total across searched servers", docs.len()),
            };
            let _ = write!(text, "\n\n{remaining} other tools not matched; {hint}.");
        }
    }
    text
}
