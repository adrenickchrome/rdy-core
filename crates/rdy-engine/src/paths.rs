//! Paths: readable names for folders and docs, usable wherever an id is (addendum B §2.4).
use crate::error::*;
use crate::{Materialized, Rdy, ReadState, Scope};
use crate::{Session, WriteRequest, WriteResult};
use rdy_model::{Block, BlockId, tree};
use serde::Serialize;
use serde_json::json;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// A logical path (slash-separated, as stored and shown) under the host folder `root`: each
/// segment joins on its own, so the host separator is used and a segment never changes the root
/// (a drive letter or a leading slash in `logical` is not special here).
pub fn native_join(root: &Path, logical: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for seg in logical.split('/').filter(|s| !s.is_empty()) {
        p.push(seg);
    }
    p
}

/// The logical path (slash-separated) of a host path that is relative to a root: normal
/// components only. A drive, a UNC prefix, a root, `.`, `..` or a name that is not UTF-8 gives
/// `None`, as does an empty path.
pub fn logical_of(rel: &Path) -> Option<String> {
    let parts: Option<Vec<&str>> = rel
        .components()
        .map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    parts.filter(|p| !p.is_empty()).map(|p| p.join("/"))
}

pub(crate) fn resolve_in(m: &Materialized, path: &str) -> Result<BlockId, RdyError> {
    m.resolve_path(path).map_err(|miss| {
        let at = miss
            .reached
            .clone()
            .unwrap_or_else(|| "the top level".into());
        if miss.ambiguous.len() > 1 {
            return RdyError::new(
                E_UNKNOWN_BLOCK,
                format!(
                    "{path:?} matches more than one name under {at} ignoring case: {}",
                    miss.ambiguous.join(", ")
                ),
                "write the name with its exact case",
            );
        }
        let fix = if miss.children.is_empty() {
            format!("{at} is empty; list the tree with rdy ls")
        } else {
            format!("names under {at}: {}", miss.children.join(", "))
        };
        RdyError::new(
            E_UNKNOWN_BLOCK,
            format!("no folder or doc at {path:?}"),
            fix,
        )
    })
}

impl ReadState {
    pub fn resolve_path(&self, scope: &Scope, path: &str) -> Result<BlockId, RdyError> {
        let m = self.materialized(scope)?;
        resolve_in(&m, path)
    }

    /// Text matching the id grammar is an id (not checked to exist); anything else is a key,
    /// else a path (a text that is both, naming different blocks, is refused).
    pub fn resolve_id(&self, scope: &Scope, text: &str) -> Result<BlockId, RdyError> {
        let id = crate::keys::resolve_text(&*self.materialized(scope)?, text)?;
        // stage-1 coverage (D-DAXES): what the running call addresses
        crate::instruction_coverage::note_resolved(scope, &id);
        Ok(id)
    }

    pub fn path_of(&self, scope: &Scope, id: &BlockId) -> Result<Option<String>, RdyError> {
        let m = self.materialized(scope)?;
        if m.get(id).is_none() {
            return Err(RdyError::new(
                E_UNKNOWN_BLOCK,
                format!("no block {id}"),
                self.missing_block_fix(scope, id, "check the id with rdy_read"),
            ));
        }
        Ok(m.path_of(id))
    }
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TreeNode {
    pub path: String,
    pub name: String,
    pub id: String,
    #[serde(rename = "type")]
    pub block_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<TreeNode>,
    /// Folders and docs below this node that are left out.
    #[serde(skip_serializing_if = "is_zero")]
    pub collapsed: usize,
}

/// Folders and docs below `id` (iterative: a damaged store may nest very deep).
fn count_below(m: &Materialized, id: &BlockId) -> usize {
    let mut n = 0;
    let mut stack = vec![id.clone()];
    // each block is visited at most once unless the store holds a parent loop
    for _ in 0..=m.len() {
        let Some(cur) = stack.pop() else { break };
        for c in m.children(Some(&cur)) {
            if tree::is_tree_type(&c.block_type) {
                n += 1;
                stack.push(c.id.clone());
            }
        }
    }
    n
}

/// `level` is how many folders are above `b`; below `tree::MAX_FOLDER_DEPTH` (only a damaged
/// store nests deeper) the tree is collapsed rather than walked.
fn node(
    m: &Materialized,
    b: &Block,
    path: String,
    name: String,
    depth: Option<u32>,
    level: usize,
) -> TreeNode {
    let depth = if level >= tree::MAX_FOLDER_DEPTH {
        Some(0)
    } else {
        depth
    };
    let (children, collapsed) = match (b.block_type == tree::FOLDER, depth) {
        (false, _) => (vec![], 0),
        (true, Some(0)) => (vec![], count_below(m, &b.id)),
        (true, d) => (
            nodes_under(m, Some(&b.id), &path, d.map(|d| d - 1), level + 1),
            0,
        ),
    };
    TreeNode {
        name,
        id: b.id.to_string(),
        block_type: b.block_type.clone(),
        // a removed doc or folder is named by its id and labelled with the notice (D-3M81W)
        title: m.label_of(&b.id).map(String::from),
        doc_type: b.field_str("doc_type").map(String::from),
        lifecycle: b.field_str("lifecycle").map(String::from),
        children,
        collapsed,
        path,
    }
}

fn nodes_under(
    m: &Materialized,
    parent: Option<&BlockId>,
    prefix: &str,
    depth: Option<u32>,
    level: usize,
) -> Vec<TreeNode> {
    let names = m.names_under(parent);
    m.children(parent)
        .into_iter()
        .filter_map(|b| {
            let name = names.get(&b.id)?.clone();
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            Some(node(m, b, path, name, depth, level))
        })
        .collect()
}

impl ReadState {
    /// The whole tree (no path, no depth cap), memoised for the life of this state.
    pub fn tree_full(&self, scope: &Scope) -> Result<Arc<Vec<TreeNode>>, RdyError> {
        let built = self.built(scope)?;
        Ok(Arc::clone(built.tree.get_or_init(|| {
            Arc::new(nodes_under(&built.m, None, "", None, 0))
        })))
    }

    pub fn tree(
        &self,
        scope: &Scope,
        path: Option<&str>,
        depth: Option<u32>,
    ) -> Result<Vec<TreeNode>, RdyError> {
        if path.is_none() && depth.is_none() {
            return Ok((*self.tree_full(scope)?).clone());
        }
        let m = self.materialized(scope)?;
        let Some(p) = path else {
            return Ok(nodes_under(&m, None, "", depth, 0));
        };
        let id = resolve_in(&m, p)?;
        let b = m.get(&id).expect("resolved");
        let full = m.path_of(&id).unwrap_or_default();
        let name = m.name_of(&id).unwrap_or_default();
        let level = m.folder_depth(&id) - usize::from(b.block_type == tree::FOLDER);
        Ok(vec![node(&m, b, full, name, depth, level)])
    }
}

/// The doc type a new doc takes when none is named: the pack's default, or the new-doc refusal.
pub(crate) fn default_doc_type(pack: &rdy_schema::Pack) -> Result<String, RdyError> {
    pack.default_doc_type.clone().ok_or_else(|| {
        RdyError::new(
            E_BAD_INPUT,
            format!("pack {} has no default_doc_type", pack.name),
            format!(
                "pass --type, one of: {}",
                pack.doc_types
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )
    })
}

/// The ops, as JSON, that create the skeleton sections of a doc of type `doc_type` under the doc
/// that `parent` names: none when the pack has no `section` type. They read nothing.
pub(crate) fn skeleton_ops(
    pack: &rdy_schema::Pack,
    doc_type: &str,
    parent: &str,
) -> Vec<serde_json::Value> {
    if !pack.block_types.contains_key("section") {
        return vec![];
    }
    let Some(def) = pack.doc_types.get(doc_type) else {
        return vec![];
    };
    def.skeleton
        .iter()
        .enumerate()
        .map(|(k, sec)| {
            json!({"op": "create", "type": "section", "id": format!("$s{k}"), "parent": parent, "fields": {"title": sec.title}})
        })
        .collect()
}

impl Rdy {
    pub fn new_folder(
        &mut self,
        s: &Session,
        view: &str,
        path: &str,
    ) -> Result<WriteResult, RdyError> {
        self.new_at(s, view, path, None)
    }

    pub fn new_doc(
        &mut self,
        s: &Session,
        view: &str,
        path: &str,
        doc_type: Option<&str>,
        title: Option<&str>,
    ) -> Result<WriteResult, RdyError> {
        let dt = match doc_type {
            Some(t) => t.to_string(),
            None => default_doc_type(&self.pack)?,
        };
        self.new_at(s, view, path, Some((dt, title.map(String::from))))
    }

    fn new_at(
        &mut self,
        s: &Session,
        view: &str,
        path: &str,
        doc: Option<(String, Option<String>)>,
    ) -> Result<WriteResult, RdyError> {
        let segs: Vec<&str> = path.split('/').filter(|x| !x.is_empty()).collect();
        let Some((last, dirs)) = segs.split_last() else {
            return Err(RdyError::new(
                E_BAD_INPUT,
                "the path is empty",
                "pass a path such as wallets/transactions",
            ));
        };
        let m = self.read().materialized(&Scope::View(view.to_string()))?;
        let mut parent: Option<BlockId> = None;
        let mut parent_ref: Option<String> = None;
        let mut ops = vec![];
        for (i, seg) in dirs.iter().enumerate() {
            if ops.is_empty()
                && let Ok(id) = m.child_named(parent.as_ref(), seg)
            {
                let b = m.get(&id).expect("named child exists");
                if b.block_type != tree::FOLDER {
                    return Err(RdyError::new(
                        E_BAD_INPUT,
                        format!(
                            "{} is a {}, not a folder",
                            m.path_of(&id).unwrap_or_default(),
                            b.block_type
                        ),
                        "put new folders and docs inside a folder",
                    ));
                }
                parent_ref = Some(id.to_string());
                parent = Some(id);
                continue;
            }
            let ph = format!("$folder{i}");
            ops.push(json!({"op": "create", "type": tree::FOLDER, "id": ph, "parent": parent_ref, "fields": {"name": seg}}));
            parent_ref = Some(ph);
        }
        if ops.is_empty() && m.child_named(parent.as_ref(), last).is_ok() {
            return Err(RdyError::new(
                E_PATH_CLASH,
                format!("{path} already exists"),
                "choose another name, or edit the existing one",
            ));
        }
        let kind = match &doc {
            None => {
                ops.push(json!({"op": "create", "type": tree::FOLDER, "parent": parent_ref, "fields": {"name": last}}));
                "folder"
            }
            Some((dt, title)) => {
                ops.push(json!({"op": "create", "type": tree::DOC, "id": "$doc", "parent": parent_ref,
                    "fields": {"name": last, "title": title.clone().unwrap_or_else(|| last.to_string()), "doc_type": dt}}));
                ops.extend(skeleton_ops(&self.pack, dt, "$doc"));
                "doc"
            }
        };
        let ops = serde_json::from_value(serde_json::Value::Array(ops))
            .expect("ops built above are valid");
        self.write(
            s,
            WriteRequest {
                view: view.into(),
                ops,
                justification: None,
                message: format!("new {kind} {path}"),
            },
        )
    }
}
