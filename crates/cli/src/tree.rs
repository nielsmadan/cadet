use crate::json::{KeyOutput, ParentOutput, SCHEMA_VERSION, SubTaskCountsOutput};
use crate::{output, terminal_safe};
use cadet_app::TreeResult;
use cadet_core::{SubTaskCounts, TreeNode};
use cadet_sources::ProjectNames;
use serde::Serialize;

#[derive(Serialize)]
struct TreeOutput {
    schema_version: u8,
    roots: Vec<TreeNodeOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cached: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    as_of: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct TreeNodeOutput {
    uid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[serde(flatten)]
    key: KeyOutput,
    title: String,
    state: String,
    priority: String,
    due: Option<String>,
    is_terminal: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<ParentOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sub_tasks: Option<SubTaskCountsOutput>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    cycle: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    children: Vec<TreeNodeOutput>,
}

impl TreeNodeOutput {
    fn from_tree(root: &TreeNode, names: &ProjectNames, default_project: Option<&str>) -> Self {
        struct Frame<'a> {
            node: &'a TreeNode,
            next_child: usize,
            built_children: Vec<TreeNodeOutput>,
        }
        let make = |node: &TreeNode, children: Vec<TreeNodeOutput>| TreeNodeOutput {
            uid: node.uid.clone(),
            project: node
                .project
                .clone()
                .or_else(|| default_project.map(str::to_string)),
            key: KeyOutput::from_text(names, node.project.as_deref(), &node.key),
            title: node.title.clone(),
            state: node.state.clone(),
            priority: node.priority.as_str().to_string(),
            due: node.due.clone(),
            is_terminal: node.is_terminal,
            parent: node
                .parent
                .as_ref()
                .map(|parent| ParentOutput::new(names, parent)),
            sub_tasks: (node.counts.total > 0).then(|| SubTaskCountsOutput::from(node.counts)),
            cycle: node.cycle,
            children,
        };
        let mut stack = vec![Frame {
            node: root,
            next_child: 0,
            built_children: Vec::new(),
        }];
        loop {
            let top = stack.last_mut().expect("non-empty frame stack");
            if top.next_child < top.node.children.len() {
                let child = &top.node.children[top.next_child];
                top.next_child += 1;
                stack.push(Frame {
                    node: child,
                    next_child: 0,
                    built_children: Vec::new(),
                });
            } else {
                let done = stack.pop().expect("non-empty frame stack");
                let built = make(done.node, done.built_children);
                if let Some(parent) = stack.last_mut() {
                    parent.built_children.push(built);
                } else {
                    return built;
                }
            }
        }
    }
}

pub(crate) fn format_tree(
    result: &TreeResult,
    names: &ProjectNames,
    default_project: Option<&str>,
    json: bool,
    cached: bool,
    as_of: Option<String>,
    extra_warnings: Vec<String>,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut warnings = extra_warnings;
    for w in &result.warnings {
        if !warnings.contains(w) {
            warnings.push(w.clone());
        }
    }
    let mut out = String::new();
    if json {
        let payload = TreeOutput {
            schema_version: SCHEMA_VERSION,
            roots: result
                .roots
                .iter()
                .map(|r| TreeNodeOutput::from_tree(r, names, default_project))
                .collect(),
            cached: cached.then_some(true),
            as_of: if cached { as_of } else { None },
            warnings,
        };
        output::push_line(
            &mut out,
            format_args!("{}", serde_json::to_string(&payload)?),
        );
        return Ok(out);
    }
    if result.roots.is_empty() {
        output::push_line(&mut out, format_args!("no tasks"));
        return Ok(out);
    }
    for (idx, root) in result.roots.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        render_root(&mut out, names, root);
    }
    Ok(out)
}

fn format_counts(counts: SubTaskCounts) -> String {
    if counts.total == 0 {
        return String::new();
    }
    if counts.incomplete {
        format!(" ({}/{} done, incomplete)", counts.done, counts.total)
    } else {
        format!(" ({}/{} done)", counts.done, counts.total)
    }
}

fn format_node_line(names: &ProjectNames, node: &TreeNode) -> String {
    let shown = names.client_key_text(node.project.as_deref(), &node.key);
    let key = match &node.project {
        Some(project) => format!("{}/{}", terminal_safe(project), terminal_safe(&shown)),
        None => terminal_safe(&shown),
    };
    let state = terminal_safe(&node.state);
    let title = terminal_safe(&node.title);
    let counts = if node.cycle {
        String::new()
    } else {
        format_counts(node.counts)
    };
    let cycle = if node.cycle { " (cycle)" } else { "" };
    format!("{key}  {state}  {title}{counts}{cycle}")
}

fn render_root(out: &mut String, names: &ProjectNames, root: &TreeNode) {
    output::push_line(out, format_args!("{}", format_node_line(names, root)));
    struct Frame<'a> {
        children: &'a [TreeNode],
        next: usize,
        prev_prefix_len: usize,
    }
    let mut prefix = String::new();
    let mut stack = vec![Frame {
        children: &root.children,
        next: 0,
        prev_prefix_len: 0,
    }];
    while let Some(frame) = stack.last_mut() {
        if frame.next < frame.children.len() {
            let idx = frame.next;
            frame.next += 1;
            let child = &frame.children[idx];
            let is_last = idx + 1 == frame.children.len();
            let connector = if is_last { "└── " } else { "├── " };
            output::push_line(
                out,
                format_args!("{prefix}{connector}{}", format_node_line(names, child)),
            );
            if !child.children.is_empty() {
                let prev_len = prefix.len();
                prefix.push_str(if is_last { "    " } else { "│   " });
                stack.push(Frame {
                    children: &child.children,
                    next: 0,
                    prev_prefix_len: prev_len,
                });
            }
        } else {
            let done = stack.pop().expect("non-empty frame stack");
            prefix.truncate(done.prev_prefix_len);
        }
    }
}
