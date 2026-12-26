//! r6206 (D-DAXES, D-4W1ZR, D-SDSV2; O5, O12): a proposal's approval card freezes which covering
//! rulesets the proposing agent session never held, in one `Instruction coverage` fact placed
//! right after `Change plan`. The fact is the proposer's: a later load does not change a stored
//! card, and a fresh assessment copies it from the old one instead of working it out again from
//! the approver. Each test writes the expected words and digest out here, so that the test owns
//! them.
use crate::common;

use rdy_engine::answer::AnswerRequest;
use rdy_engine::answer::relay::RelayInput;
use rdy_engine::engine::{Engine, Local};
use rdy_engine::instruction_coverage::{
    CoverageInput, InstructionAct, ToolInput, covering, covering_menu, covering_tool,
};
use rdy_engine::instructions::{
    self, Caller, Contribution, Layer, LoadRequest, MenuEntry, PersonHost,
};
use rdy_engine::instructions_config::{PersonPath, PersonSource};
use rdy_engine::kungfu_session::SessionRegistry;
use rdy_engine::pending::{CARD_MAX_TOKENS, Item, PendingQuery};
use rdy_engine::*;
use rdy_model::*;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const PERSON: &str = "human:qa";
const FACT: &str = "Instruction coverage";
const ALL_HELD: &str = "All covering rulesets were held.";

fn writer() -> Session {
    Session::human(PERSON.into(), Role::Writer).unwrap()
}

fn approver() -> Session {
    Session::human(PERSON.into(), Role::Approver).unwrap()
}

fn agent() -> Session {
    Session::agent("agent:a".into(), Some("r1".into()), Role::Writer).unwrap()
}

fn caller() -> Caller {
    Caller {
        actor: "agent:a".into(),
        run: Some("r1".into()),
    }
}

fn id(s: &str) -> BlockId {
    BlockId::parse(s).unwrap()
}

fn typo() -> Option<Justification> {
    Some(Justification::Editorial {
        class: EditorialClass::Typo,
        reason: "typo".into(),
    })
}

/// A person layer that is missing: its meta project does not exist, so no person ruleset
/// covers anything and nothing is read from it.
struct NoPerson(PathBuf);

impl PersonHost for NoPerson {
    fn locate(&self) -> Result<PersonSource, RdyError> {
        Ok(PersonSource {
            path: PersonPath::Default(self.0.clone()),
            origin: None,
            warnings: vec![],
            config_file: None,
        })
    }

    fn fetch(
        &self,
        _meta: &Path,
        _load: &LoadRequest,
        _caller: &Caller,
    ) -> Result<Contribution, RdyError> {
        panic!("no person layer is read")
    }
}

fn put(
    r: &mut Rdy,
    s: &Session,
    view: &str,
    ops: Value,
    justification: Option<Justification>,
) -> Result<WriteResult, RdyError> {
    r.write(
        s,
        WriteRequest {
            view: view.into(),
            ops: parse_ops(ops.as_array().unwrap().clone()).unwrap(),
            justification,
            message: format!("write to {view}"),
        },
    )
}

/// Proposes and lands `view` as the person, its exceptions confirmed.
fn land(r: &mut Rdy, view: &str) {
    let p = r
        .propose(&writer(), view, view, Some(common::TEST_SUMMARY))
        .unwrap_or_else(|e| panic!("propose {view}: {e} {:#?}", e.issues));
    assert!(p.ready, "{view}: {:#?}", p.issues);
    common::confirm_exceptions(r, &approver(), &p);
    r.land(&approver(), &p.id)
        .unwrap_or_else(|e| panic!("land {view}: {e}"));
}

/// A project with doc `notes` (claims x and y, y citing x), and one stored ruleset for each
/// `(name, selectors)` of `sets`, each instruction with a landed decision as its reason. Returns
/// the project directory, x, y, the section, and each ruleset's handle.
struct Seeded {
    _dir: tempfile::TempDir,
    path: PathBuf,
    no_meta: PathBuf,
    x: BlockId,
    y: BlockId,
    section: BlockId,
    handles: Vec<String>,
}

fn seeded(sets: &[(&str, &[&str])]) -> Seeded {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p");
    let mut r = Rdy::init(&path, "rdy-standard").unwrap();
    let w = put(
        &mut r,
        &writer(),
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$n", "fields": {"name": "notes", "title": "Notes", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$t", "parent": "$n", "fields": {"title": "Ideas"}},
            {"op": "create", "type": "claim", "id": "$x", "parent": "$t", "body": "X holds."},
            {"op": "create", "type": "claim", "id": "$y", "parent": "$t", "body": "Y builds on {{$x}}."},
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "decisions", "title": "Decisions", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}}
        ]),
        None,
    )
    .unwrap();
    land(&mut r, "seed");
    let reason = r
        .decide(
            &writer(),
            "why",
            DecisionInput {
                parent: w.created["$s"].clone(),
                statement: "Rules keep agents consistent".into(),
                ..Default::default()
            },
        )
        .unwrap()
        .created["$decision"]
        .clone();
    land(&mut r, "why");
    let mut ops = vec![];
    for (i, (name, sels)) in sets.iter().enumerate() {
        ops.push(
            json!({"op": "create", "type": "doc", "id": format!("$r{i}"),
            "fields": {"name": format!("rules-{name}"), "title": name, "doc_type": "page"}}),
        );
        ops.push(
            json!({"op": "create", "type": "instruction", "parent": format!("$r{i}"),
            "fields": {"applies_to": sels}, "body": format!("Rule text of {name}."),
            "links": {"decided_by": [{"target": reason}]}}),
        );
    }
    let rules = put(&mut r, &writer(), "rules", Value::Array(ops), None).unwrap();
    land(&mut r, "rules");
    r.close().unwrap();
    Seeded {
        no_meta: dir.path().join("no-home").join(".rdy").join("meta"),
        _dir: dir,
        path,
        x: id(&w.created["$x"]),
        y: id(&w.created["$y"]),
        section: id(&w.created["$t"]),
        handles: (0..sets.len())
            .map(|i| format!("project:{}", rules.created[&format!("$r{i}")]))
            .collect(),
    }
}

impl Seeded {
    /// The in-process engine of the project, with the agent session marks `marks`.
    fn engine(&self, marks: &Arc<SessionRegistry>) -> Local {
        Local::open(&self.path)
            .unwrap()
            .with_person_host(Arc::new(NoPerson(self.no_meta.clone())))
            .with_instruction_sessions(Arc::clone(marks))
    }
}

/// The agent writes `ops` into `view` and proposes it; returns the version's ref.
fn agent_proposes(e: &Local, view: &str, ops: Value) -> String {
    let view = view.to_string();
    let v = e
        .write(Box::new(move |r| {
            put(r, &agent(), &view, ops, typo())?;
            let p = r.propose(&agent(), &view, &view, Some(common::TEST_SUMMARY))?;
            assert!(p.ready, "{view}: {:#?}", p.issues);
            Ok(json!(p.r#ref))
        }))
        .unwrap_or_else(|e| panic!("the agent proposes: {e} {:#?}", e.issues));
    v.as_str().unwrap().to_string()
}

fn queue(e: &Local) -> Vec<Item> {
    e.read()
        .pending(&PendingQuery {
            person: PERSON.into(),
            session_ref: None,
            max_tokens: CARD_MAX_TOKENS,
        })
        .expect("pending")
        .items
}

fn item_of(e: &Local, r#ref: &str) -> Item {
    queue(e)
        .into_iter()
        .find(|i| i.r#ref == r#ref)
        .unwrap_or_else(|| panic!("no item {ref}"))
}

/// The coverage fact of `item`, which stands right after `Change plan`.
fn coverage(item: &Item) -> String {
    let names: Vec<&str> = item.facts.iter().map(|f| f.name.as_ref()).collect();
    let at = names
        .iter()
        .position(|n| *n == FACT)
        .unwrap_or_else(|| panic!("no {FACT} fact in {names:?}"));
    let plan = names
        .iter()
        .position(|n| *n == "Change plan")
        .unwrap_or_else(|| panic!("no Change plan fact in {names:?}"));
    assert_eq!(at, plan + 1, "{names:?}");
    assert_eq!(names.iter().filter(|n| **n == FACT).count(), 1, "{names:?}");
    item.facts[at].value.clone()
}

/// The digest of the missing handles `sorted`, as D-DAXES writes it.
fn digest(sorted: &[&str]) -> String {
    let mut bytes = b"rdy-instruction-coverage-1\0".to_vec();
    bytes.extend_from_slice(&(sorted.len() as u64).to_le_bytes());
    for h in sorted {
        bytes.extend_from_slice(&(h.len() as u64).to_le_bytes());
        bytes.extend_from_slice(h.as_bytes());
    }
    Hash::of(&bytes).to_string()
}

/// The fact value naming the missing handles `missing`, every one kept.
fn not_held(missing: &[&str]) -> String {
    let mut sorted = missing.to_vec();
    sorted.sort();
    format!(
        "Not held by the proposing session: {}. Coverage digest: {}.",
        sorted.join(", "),
        digest(&sorted)
    )
}

/// The person approves `r#ref` bound to `card_hash`.
fn approve(e: &Local, r#ref: &str, card_hash: &str) -> Result<Value, RdyError> {
    let (r#ref, card_hash) = (r#ref.to_string(), card_hash.to_string());
    e.write(Box::new(move |r| {
        let info = r.answer(
            &approver(),
            PERSON,
            AnswerRequest {
                r#ref,
                option: "approve".into(),
                card_hash: Some(card_hash),
                note: None,
                relay: RelayInput::default(),
                brief: None,
            },
        )?;
        Ok(json!(info.landing.is_some()))
    }))
}

#[test]
fn r6206_propose_freezes_missing_rulesets() {
    let fx = seeded(&[
        ("claims", &["type:claim"]),
        ("writes", &["act:write"]),
        ("decisions", &["act:decide"]),
        ("reviews", &["act:review"]),
        ("everything", &["all"]),
    ]);
    let [claims, writes, decisions, reviews, everything] =
        [0, 1, 2, 3, 4].map(|i| fx.handles[i].as_str());
    let marks = Arc::new(SessionRegistry::new());
    let e = fx.engine(&marks);

    // a claim update: write and propose acts, one claim; the review and `all` rulesets cover
    // nothing here, and the decide ruleset covers no decision change
    let first = agent_proposes(
        &e,
        "r1",
        json!([{"op": "update", "id": fx.x.to_string(), "body": "X holds, as written."}]),
    );
    let shown = item_of(&e, &first);
    let frozen = not_held(&[claims, writes]);
    assert_eq!(coverage(&shown), frozen);
    assert!(!frozen.contains(reviews) && !frozen.contains(everything));
    assert!(shown.card.contains(&frozen), "{}", shown.card);
    // no rule text is in the card
    assert!(!shown.card.contains("Rule text of"), "{}", shown.card);

    // a later load changes nothing the stored card shows, nor its hash
    marks.mark_delivered(&caller(), claims, "kf-00000001");
    marks.mark_delivered(&caller(), writes, "kf-00000002");
    let again = item_of(&e, &first);
    assert_eq!(coverage(&again), frozen);
    assert_eq!(again.card_hash, shown.card_hash);
    assert_eq!(again.card, shown.card);

    // the next proposal of the same session held both
    let second = agent_proposes(
        &e,
        "r1-two",
        json!([{"op": "update", "id": fx.y.to_string(), "body": format!("Y builds on {{{{{}}}}} again.", fx.x)}]),
    );
    assert_eq!(coverage(&item_of(&e, &second)), ALL_HELD);

    // a decision adds the decide act; the claim and write rulesets are held
    let section = fx.section.to_string();
    let v = e
        .write(Box::new(move |r| {
            r.decide(
                &agent(),
                "r1-three",
                DecisionInput {
                    parent: section,
                    statement: "Ideas stay short".into(),
                    ..Default::default()
                },
            )?;
            let p = r.propose(&agent(), "r1-three", "r1-three", Some(common::TEST_SUMMARY))?;
            assert!(p.ready, "{:#?}", p.issues);
            Ok(json!(p.r#ref))
        }))
        .unwrap();
    let third = item_of(&e, v.as_str().unwrap());
    assert_eq!(coverage(&third), not_held(&[decisions]));
}

#[test]
fn r6206_fresh_assessment_keeps_proposer_coverage() {
    let fx = seeded(&[("claims", &["type:claim"]), ("writes", &["act:write"])]);
    let (claims, writes) = (fx.handles[0].as_str(), fx.handles[1].as_str());
    let marks = Arc::new(SessionRegistry::new());
    let e = fx.engine(&marks);
    let p = agent_proposes(
        &e,
        "r1",
        json!([{"op": "update", "id": fx.x.to_string(), "body": "X holds twice."}]),
    );
    let shown = item_of(&e, &p);
    let frozen = not_held(&[claims, writes]);
    assert_eq!(coverage(&shown), frozen);

    // the proposer loads both afterwards: working the fact out again would read "all held"
    marks.mark_delivered(&caller(), claims, "kf-00000001");
    marks.mark_delivered(&caller(), writes, "kf-00000002");

    // a landing in the version's reach moves its card
    let (y, x) = (fx.y.to_string(), fx.x.to_string());
    e.write(Box::new(move |r| {
        put(
            r,
            &writer(),
            "l",
            json!([{"op": "update", "id": y, "body": format!("Y builds on {{{{{x}}}}} twice.")}]),
            typo(),
        )?;
        land(r, "l");
        Ok(Value::Null)
    }))
    .unwrap();
    let err = approve(&e, &p, &shown.card_hash).unwrap_err();
    assert_eq!(err.code, E_PROPOSAL_MOVED, "{err:#?}");
    // the corrected card carries the proposer's fact, copied as the old assessment held it
    let corrected = err.corrected.clone().expect("a corrected card");
    let text = corrected["card"]["card"]
        .as_str()
        .expect("the corrected card's text");
    assert!(text.contains(&frozen), "{corrected}");
    let fresh = item_of(&e, &p);
    assert_eq!(corrected["card"]["card_hash"], json!(fresh.card_hash));
    assert_ne!(fresh.card_hash, shown.card_hash);
    assert_eq!(coverage(&fresh), frozen);
    assert_eq!(fresh.card, shown.card, "the prose is the same");
    // the approver, a person with no agent marks, does not change it either; the fresh card lands
    let landed = approve(&e, &p, &fresh.card_hash).expect("the corrected card lands");
    assert_eq!(landed, json!(true));
}

/// ap74 (D-5HE10): a profile selector covers no act, type, area, path or command, also when its
/// name is the word that another form would match, so the card names no ruleset for it.
#[test]
fn ap74_t2_a_profile_selector_covers_no_call() {
    let fx = seeded(&[
        ("write", &["profile:write"]),
        ("claim", &["profile:claim"]),
        ("reviewer", &["profile:reviewer"]),
        ("cargo", &["profile:cargo"]),
    ]);
    let input = CoverageInput {
        acts: InstructionAct::ALL.into_iter().collect(),
        blocks: ["claim", "reviewer", "write"]
            .map(|w| (w.to_string(), w.to_string()))
            .to_vec(),
    };
    let tool = ToolInput::read(
        &fx.path,
        &["claim", "reviewer", "write"].map(|w| fx.path.join(w).display().to_string()),
        Some("cargo test; write; reviewer"),
    );
    assert!(!tool.is_empty());
    let r = Rdy::open(&fx.path).unwrap();
    let inventory = instructions::inventory(&r.read(), Layer::Project).unwrap();
    let hints: Vec<&str> = inventory
        .entries()
        .iter()
        .flat_map(|e| &e.rows)
        .flat_map(|row| &row.selectors)
        .map(String::as_str)
        .collect();
    for w in ["write", "claim", "reviewer", "cargo"] {
        assert!(
            hints.contains(&format!("profile:{w}").as_str()),
            "{hints:?}"
        );
    }
    assert_eq!(covering(&inventory, &input), Vec::<String>::new());
    assert_eq!(covering_tool(&inventory, &tool), Vec::<String>::new());
    let menu = [MenuEntry {
        id: fx.handles[0].clone(),
        name: "write".to_string(),
        when: String::new(),
        layer: Layer::Project,
        required: false,
        tokens: 1,
        hints: hints.iter().map(|s| s.to_string()).collect(),
    }];
    assert_eq!(covering_menu(&menu, &input), Vec::<String>::new());
    r.close().unwrap();

    // a proposal of an agent that loaded nothing: no ruleset is named as not held
    let marks = Arc::new(SessionRegistry::new());
    let e = fx.engine(&marks);
    let p = agent_proposes(
        &e,
        "r1",
        json!([{"op": "update", "id": fx.x.to_string(), "body": "X holds, as written."}]),
    );
    assert_eq!(coverage(&item_of(&e, &p)), ALL_HELD);
}
