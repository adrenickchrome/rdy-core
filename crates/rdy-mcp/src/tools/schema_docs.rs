//! The schema text constants that rdy_schema and the tool descriptions quote.

use serde_json::Value;

pub(super) const NAME_RULES: &str = "names: 1-64 characters from A-Z a-z 0-9 . _ -; not starting with . or _; not ending .yaml or .yml; not index; not shaped like a block id; not a Windows device name (con, prn, aux, nul, com1-9, lpt1-9); unique among siblings ignoring case. Omit name on create to have one assigned from the title.";

/// Every write op and its JSON shape (`?` marks optional keys). rdy_schema lists them under
/// "ops", and rdy_write's `ops` description repeats them; a QA test keeps the two in step.
pub const WRITE_OPS: &[(&str, &str)] = &[
    (
        "create",
        r#"{"op":"create","type":<type>,"id":"$name"?,"parent":<id or path>?,"after":<sibling>?,"before":<sibling>?,"fields":{..}?,"body":".."?,"links":{..}?}"#,
    ),
    (
        "update",
        r#"{"op":"update","id":<id or path>,"base":<version>?,"fields":{..}?,"unset":[<field>]?,"body":".."?,"links":{..}?,"type":<new type>?,"move_to":{"parent":<id or path>?,"after":<sibling>?,"before":<sibling>?}?} type changes a content block's type in place (same id); move_to moves it in the same op."#,
    ),
    (
        "move",
        r#"{"op":"move","id":<id or path>,"base":<version>?,"parent":<id or path>?,"after":<sibling>?,"before":<sibling>?}"#,
    ),
    (
        "delete",
        r#"{"op":"delete","id":<id or path>,"base":<version>?}"#,
    ),
    ("rebalance", r#"{"op":"rebalance","parent":<id or path>?}"#),
    (
        "repin",
        r#"{"op":"repin","id":<id or path>,"base":<version>?,"targets":[<id or path>]?,"code":<true>?} code: true also records the code state the block's reflects globs match now, and clears its code suspect; the block must declare reflects."#,
    ),
    (
        "reaffirm",
        r#"{"op":"reaffirm","id":<decision id>?,"because":<id or path>?,"base":<version>?,"targets":[<id or path>]?,"reason":<1 to 2000 characters>} Give id or because, not both: id re-affirms one suspect accepted decision, and because re-affirms every decision in the view that is suspect on that block. reason is required. targets limits the op to the suspects on those blocks (default: every current suspect). base goes with id only: it is the version of the decision you read, and the op is refused if the decision has moved. The decision keeps its ruling, body and links."#,
    ),
    (
        "markdown",
        r#"{"op":"markdown","id":<doc id or path>,"markdown":<the edited Markdown>} rewrites one whole doc from its edited Markdown read, and is the only op of its write. Read the whole doc in one page with rdy_read in markdown format, and keep the anchors and end marks. A block with no anchor is new. A missing anchor deletes that content block or section, and a supporting block is never changed or deleted. A delete is refused while the block's own anchor is still in the text. The write always needs a brief that covers the doc, a draft doc too."#,
    ),
];

/// rf8 (D-4WC6R, D-XC9B9): how a write is justified, in rdy_write's description and its
/// `reflects` parameter.
pub const JUSTIFICATION_GUIDE: &str = "Pass one of implements, editorial or reflects. reflects is {sources?: [source id, key or path], code?: true}. A source created in this write counts if the final state holds it. code: true records the code state of each written block with reflects globs.";

/// The change plan section of `rdy_schema` (D-4JMPH; reference/mcp-tools p-RW856, p-6YBR7;
/// agents/working-with-agents n-EVMGG). Its first paragraph is the write guidance, word for word.
pub const CHANGE_PLAN_DOC: &str = "Before proposing, read rdy_plan and close or defer each item. Give every deferral a reason. Re-affirm a suspect decision that still holds with a reaffirm op, and supersede one that does not.\n\nItem kinds: update (change the subject to follow the decision), rejustify (give the subject a new justification), reaffirm (re-affirm the subject against the decision), confirm (confirm the subject as it is) and update_implementation (change the code that implements the decision). A tension item (kind tension, id tn- and 12 hex digits) asks the author to answer an advisory tension of the version: confirm accepts it as it is, and dismiss says it does not apply. Each needs a reason. Each item has an id (pi- and 16 hex digits), a kind, a subject, a cause, a causes list, an edge and a state: open, closed or deferred. Neighbor confirms share one item per subject. causes lists every changed cause in id order; cause is the first.\n\nActs: confirm, defer, done and dismiss. A neighbor update takes confirm or defer. Other updates, rejustify and reaffirm take defer. confirm takes confirm or defer. update_implementation takes done or defer. confirm and defer need a reason (1 to 2000 characters); done keeps none. tension takes confirm or dismiss; dismiss answers only a tension item. A reasoned confirm closes a neighbor update without a deferral card. On stable content an open item refuses the approval (E_PLAN_OPEN); on drafts it warns (W_PLAN_OPEN). An unanswered tension item refuses on drafts too. In rdy_plan an answer may name group: {kind?, follow_up?, doc?, edge?} in place of item. The group answers every open item that matches each field it gives, with one act. repin: true with a confirm group repins matched confirm items in one change. Matched neighbor updates keep their reasoned confirm and do not repin. On stable content the repin needs a justification: implements, editorial or reflects, as rdy_write takes. rdy_plan {answers: [{item, act, reason?}]} records answers in the session's view, and rdy_propose {plan_answers: [...]} records them in the same batch as the proposal. item is a pi- id (a unique prefix is enough) or a cq- consequence id from the last write or proposal. All the answers are checked first, and either all are recorded or none.\n\nrdy_plan takes one selector or none (the session's view). Every reply is {scope, plan, items, counts, code, notes, next?}. view: scope view:<name>, items with state. proposal (P-<id>@<n>): scope proposal:P-<id>@<n>, items with state. landing (the full hash): scope landing:<hash>, the items the landing sealed, each with an outcome. decision (an id): scope decision:<id>, one row per seal that names it: {landing, version, items, outcomes}. counts cover every item, not only the page. A cut reply carries next: pass page: <next> alone to continue it.\n\nTwo queue cards belong to a plan. A defer card (ref defer:P-x@n) asks the person to accept or refuse the deferrals of a proposal. A reaffirm card (ref reaffirm:<cause>@<version>) asks the person whether the decisions that a changed block made suspect still hold. Each needs the person's own choice and carries no recommended option. Show its options word for word and relay the choice with rdy_answer. all_recommended refuses both kinds with <ref> has no recommended option; answer each on its own. It also refuses an approve card that shows a concern or fail check verdict that no person accepted. Keep them suspect needs a note of 1 to 2000 characters.\n\nThe reaffirm op records the reaffirmed field and a code repin records reflects_at; rdy sets both, and a write that sets or unsets either is refused. reaffirmed maps each target block id to {against, reason}: against lists the decisions that retire the target (empty when the target only changed) or is \"deleted\" when the target is gone, and reason is the re-affirmation reason. reflects_at is {files, commits}: files is a hash of the committed files the block's reflects globs match, and commits maps each linked repository to its HEAD commit (null when it has none). Neither changes the block's content hash or adds a reference.";

/// Examples of the change plan inputs, as JSON (`rdy_schema` change_plan.examples).
pub const CHANGE_PLAN_EXAMPLES: [&str; 4] = [
    r#"{"op":"reaffirm","id":"D-12345","reason":"The decision still holds after the premise changed."}"#,
    r#"{"op":"reaffirm","because":"p-12345","reason":"These decisions still hold after the premise changed."}"#,
    r#"{"op":"repin","id":"p-12345","code":true}"#,
    r#"{"view":"edit","answers":[{"item":"pi-0123456789abcdef","act":"defer","reason":"The follow-up needs a separate proposal."}]}"#,
];

pub(super) fn change_plan_examples() -> Value {
    Value::Array(
        CHANGE_PLAN_EXAMPLES
            .iter()
            .map(|e| serde_json::from_str(e).expect("CHANGE_PLAN_EXAMPLES are JSON"))
            .collect(),
    )
}

/// doc1: the shape of a block's `links`.
pub const LINK_SHAPE: &str = r#"links: {"<kind>": "<id, key or path>" | ["<target>", …] | [{"target": "<id, key or path>", "part": "<optional: the words of the target this link is about>"}]}"#;

pub const LINK_EXAMPLE: &str =
    r#"{"decided_by": [{"target": "D-W2HXR"}], "describes": [{"target": "wallets/transactions"}]}"#;

/// link1: how an update treats links.
pub const LINK_UPDATE: &str = r#"an update replaces only the link kinds it names; "<kind>": [] removes that kind; kinds it doesn't name are kept"#;

pub(super) fn link_example() -> Value {
    serde_json::from_str(LINK_EXAMPLE).expect("LINK_EXAMPLE is JSON")
}

/// What bodies and text fields accept (md1, dtext1, key1).
pub(super) const TEXT_RULES: &str = "Bodies and text fields: **bold**, *italic*, `code`, [link](https://… or a relative path), and in bodies - bullets and 1. numbered lists (indent two spaces to nest). A list item can hold more paragraphs: after a blank line, indent the paragraph under the item. A list item can also hold fenced code: indent the fence lines (three or more backticks or tildes, an optional language) under the item; the code ends at the same fence or where the item ends. Text inside a list item's fenced code is literal: a {{...}} there is text, not a reference, and no markup applies. A fence outside a list item is plain text. No raw HTML. Outside list-item fenced code, {{id}} or {{id|words}} references a block (this includes a code span: `{{id}}` is still a reference); \\{{ is a literal {{ and a leading @ in words is written \\@. fields.key: optional short human id, unique per project ignoring case: 1 to 32 characters of letters, digits and - _ ., starting with a letter, with no two separators in a row and none at the end; not shaped like a block id (1 to 3 letters, a dash and 5 characters, such as D-12345) and not starting with P-; a doc or folder created without one gets one from its path and fields.key_auto: true (rdy sets key_auto; a write that sends it is refused, and a key you write is yours). If another block holds a key rdy derived when the doc is proposed or landed, rdy gives it a new one (rdy_propose and the landing list it under keys); when a doc or folder is renamed or moved, a key rdy derived for it follows its new path (the docs and folders under it keep their keys); a key rdy derived yields to a new or renamed top-level doc or folder name equal to it and gets a suffix (the write lists both under keys); a key you set is never changed, and a clash on it is E_KEY_CLASH. fields.reflects: optional list of code path globs (e.g. crates/*/src/error.rs) this block follows; rdy_brief {code_path} lists the blocks whose globs match a file.\n\nA finding records a statement and evidence. Each evidence entry is {quote, session_ref?, question?} or {source: \"{{S-…}}\"}. Each string has 1 to 2000 characters. A source names a release, commit or spec with title, kind and locator. Both types live only in the store. With no parent, they use the decision home, or the project root when the project names none.";

/// The decision home's rule, in `rdy_schema` (FW-PR2), with the basis and time rules of a
/// decision's input (D-2WR0G).
pub const DECISIONS_RULE: &str = "Record new decisions in the decision home (rdy_decide without parent records there) and link the content they govern to them with decided_by; don't put decisions inside content docs. With no home configured, a decision with no parent sits at the project root. A decision whose authority_basis is delegated needs attested_by: name who ruled and under whose mandate in attested_by. decided_at, recorded_at, effective_from and review_by take a UTC time or a date: write an RFC 3339 UTC time, such as 2026-10-21T15:10:58Z, or a date, such as 2026-10-05.";

/// rf5 (D-Z8P09): the fields of `rdy_schema`'s example create of a finding and of a source.
/// Each is a valid write as it stands; it names no parent, so it goes to the decision home, or the
/// project root.
pub(super) fn supporting_example(block_type: &str) -> Option<Value> {
    match block_type {
        "finding" => Some(serde_json::json!({
            "statement": "The release changed retention.",
            "evidence": [{"quote": "Retention is now seven days."}]
        })),
        "source" => {
            Some(serde_json::json!({"title": "Release 2", "kind": "release", "locator": "v2"}))
        }
        _ => None,
    }
}

/// ain1 (D-4W1ZR, D-8X04F): what an instruction is, in `rdy_schema {block_type: "instruction"}`.
pub const INSTRUCTION_DOC: &str = "An instruction holds one rule for agents. Keep the rule, its why and how to apply it in one body. Put it under a doc or a section. A doc that holds instructions is a ruleset: its title names the ruleset, and its first paragraph says when to load it. applies_to holds 1 to 1024 selectors, each at most 256 bytes: all, area:<name>, type:<name>, act:<write|decide|propose|relay|review|publish|redact>, path:<glob>, command:<words> or profile:<name>. An instruction with all is required. The other selectors are hints for the agent; the rules hook uses path: and command: to warn before a covered edit or command. An area that the pack lacks warns with W_INSTRUCTION_SELECTOR and matches nothing. locked is false by default, and it counts only in a set's own project. A decided_by link to a decision is required and gives the reason: put links: {decided_by: [<decision id>]} on the create op. An instruction has no key: refer to it by its id.";

/// ain1 (D-8X04F): how a doc becomes a required ruleset, in `rdy_schema`.
pub const REQUIRED_DOC_RULE: &str = "Set required: true on a ruleset's doc to make every instruction under it required. Write it with rdy_write: update the doc's fields.";

/// ain1: `rdy_schema`'s example create of an instruction. It is a valid write once its parent
/// and decision placeholders name a doc or section and a decision.
pub(super) fn instruction_example() -> Value {
    serde_json::json!({
        "op": "create",
        "type": "instruction",
        "parent": "<doc or section id>",
        "fields": {"applies_to": ["all", "act:propose"]},
        "body": "Run the test suite before you propose.\n\nWhy: a proposal that fails its tests wastes a review.\n\nHow to apply: run the tests, fix each failure, then call rdy_propose.",
        "links": {"decided_by": [{"target": "<decision id>"}]}
    })
}

/// ain1: `rdy_schema`'s example update that makes a doc a required ruleset.
pub(super) fn required_doc_example() -> Value {
    serde_json::json!({"op": "update", "id": "<doc id>", "fields": {"required": true}})
}

/// What an entity is and how to link facts to it (FW-EN1, FW-EN3), shown by `rdy_schema`.
pub const ENTITY_RULE: &str = "Entities are the things the docs talk about: blocks of a type that defines something (term, component, actor, interface, value, entity). Give each a name and, if it helps, aliases. rdy_search on a key, name or alias returns its fact sheet. Link facts to the entities they describe (describes; affects for a decision): write responses suggest these links, and rdy_accept takes the right ones in one call. A value renders as its value and unit wherever it is referenced; a value whose value is blank renders as its name, so give every value a value.";

/// How to edit with briefings, in `rdy_schema`.
pub const EDIT_LOOP_DOC: &str = "Brief before editing: rdy_brief {ids or path} returns governs, dependents, lineage (the refines, supersedes and revokes edges of the covered blocks, in both directions: {block, kind, direction (in or out), on, summary}; the incoming refines and supersedes are dependents too), will_go_stale, suspects, inflight (other views and open proposals that change the blocks) and base (each covered block's version and the briefing token). Pass brief: <token> on rdy_write, rdy_decide, rdy_supersede (inside decision), rdy_revoke and rdy_view replay with from_file. A port needs a briefing of the target blocks even on drafts. A write that touches stable content (a block whose own or inherited lifecycle is stable before or after the op; for a create, its parent's) needs a current briefing that covers it: brief the block, or its parent to create under it. rdy_decide, rdy_supersede and rdy_revoke create a decision under a parent. Brief that parent; a briefing of the old decision does not cover it. A briefing is current while no block it recorded has moved in the write's view. Drafts need none; a stale one there only warns (W_BRIEF_STALE). E_BRIEF_REQUIRED and E_BRIEF_STALE carry a fresh briefing for exactly the blocks the write touches: retry with its base.token. Every write response lists consequences: {id, block, kind (conflict, suspect or dependent; tension (a tension the write opened: resolve it, or ask a reviewer to dismiss it)), because {edge, changed, edges?, values?, values_omitted?}, follow_up (update, confirm, reaffirm or resolve), matched?, matched_omitted?, fix?, already_written?}; max_tokens bounds them. A write that records a decision with refines, or a supersedes with a part, also lists each block the refined or partly superseded decision governs (decided_by, implements, its affects): kind dependent, follow_up confirm (a governed decision gets confirm too, or update while proposed, and no entry when it asserts nothing live), because.edge refines or supersedes. A full supersede reaches only through the refines passed to rdy_supersede, not through the ones it copies (a refines list equal to the old decision's counts as copied). A briefing of the new decision lists them in reaches: {decision, via, target, blocks}; reaches_omitted counts the blocks past 50. A cut briefing carries next and per-doc counts (docs): pass page: <next> alone, in the scope of the first page, to read the rest. Every page of a cut briefing has truncated: true and docs; the last page has no next. neighbors lists section and entity neighbors after related_decisions; neighbors_by_doc counts the full list on every page. vector_neighbors then lists advice rows {for, block, score, words, links, doc, summary}, sorted by score, for blocks that share words or links with the covered content blocks. It lists rows only when the briefing covers at most 20 content blocks: at most 2 rows for each, and each block once, under the covered block where it scores highest. vector_neighbors_skipped counts the covered content blocks it did not score: all of them in a wider briefing. For similar blocks, use rdy_search with like. Neither adds a briefing obligation. Page until next is absent. A page is stale (E_PAGE_STALE) when a paged entry other than inflight came, went or changed; inflight is advice and may shift between pages. rdy_view include, exclude and undo return consequences too, with conflict entries (follow_up resolve) for conflicts the op exposed; rdy_propose returns the consequences for canon of landing it (advice). When the version has a blocking conflict, rdy_propose returns no consequences and a consequences_error (E_CONFLICT_UNRESOLVED) that names the blocks in conflict: write each from the version you want, then propose again. An entry with already_written: true is a block your view already rewrote. Follow its follow_up and fix. For confirm, check that the block still holds. If its fix gives no other instruction, repin it unless its meaning changed. For update, rewrite it to fit the change. A repin cannot clear a target that is gone, superseded or revoked. Point the block at another target or remove the link, as its fix says. For reaffirm, re-affirm the decision with a reaffirm op if it still holds; otherwise supersede it. A reach entry (FW-LP6) needs no repin: check it and update it only if it no longer holds. Every write response also lists suggestions: {kind: link, block, link (describes or affects), target, mention, field} or {kind: entity, literal, blocks, count}. They never block; pass the ones you want to rdy_accept. A write that records a decision lists related_decisions: decisions it refines, supersedes or revokes, or that refine, supersede or revoke it, and live or proposed decisions on the same entities. Every write response carries on_change: the tensions it opened and the ones it resolved; max_tokens cuts their detail first, then counts advisory ones per kind in collapsed, and never leaves out a blocking one. The schema topics brief and consequences state the token rules and the consequence fields in short.\n\nA nondecision's follow-up comes from changed literals, not its type. The consequences topic gives the matching rules and bounds. A will_go_stale row adds states: up to eight covered literals the dependent states. It asks update when states is nonempty or rdy cut the dependent scan. It asks confirm only when states is empty after a complete scan.\n\nA decision keeps its status-based follow-up. A deleted target asks update. A full supersede lists every actionable link kind to the selected old target in because.edges. A fix write that keeps such a link reports it again in consequences with already_written: true. Change every listed link kind; an update keeps the kinds it does not name.";

/// What `rdy_brief` returns and what its token does, in `rdy_schema` (sg10).
pub const BRIEF_DOC: &str = "rdy_brief {ids?, path?, code_path?, page?, scope?, max_tokens?}: what governs the blocks, what depends on them, what will go stale, open tensions and other in-flight changes, and a token. Pass the token as brief on every write that touches stable content. A token is current while none of the briefed versions moved. Codes: E_BRIEF_REQUIRED (a stable write with no token; the reply carries a fresh briefing), E_BRIEF_STALE (a briefed version moved; brief again). Governs includes proposed decisions and decisions that affect a described entity; through names that entity. Sources follow suspects. Findings follow related_decisions. vector_neighbors follows neighbors: advice only, from shared words and links, sorted by score, at most 2 rows for each covered content block and each block once. A briefing of more than 20 content blocks lists none, and vector_neighbors_skipped counts them. For similar blocks, use rdy_search with like. Trace explains why. A briefing guards a write and stays one level deep.";

/// What a consequence entry means and what to do with it, in `rdy_schema` (sg10).
pub const CONSEQUENCES_DOC: &str = "Every write, rdy_view include/exclude/undo and propose reply carries consequences. Each entry names a block, a kind, a cause and a follow_up. Kinds are suspect, dependent, conflict and tension. Follow-ups are update, confirm, reaffirm and resolve.\n\nbecause.edge is the representative cause. because.changed names its target. because.edges lists the link kinds from the block to that target, including implements. A reference is listed only when it is because.edge.\n\nA nondecision gets update when it states a literal removed by the change, and confirm when it states none. Literals are numbers with units, code literals and entity names or aliases. Numbers use the value grammar. Units match exactly, including case. Code matches exact text between non-alphanumeric boundaries. Entity names match by entity identity.\n\nReferences are blanked, except for their explicit display words. A plain value reference does not match its rendered value.\n\nFor a write, compare the final text with both the view's base and the write's start. A literal removed against either baseline counts once. For propose, compare canon with the candidate. For a view operation, compare its before and after states. For supersede, compare the old and new decision's title and statement. For revoke, compare the old title and statement with no text. Read at most 16384 dependent bytes and 32 distinct changed literals. A cut dependent with no match gets update.\n\nbecause.values lists up to eight inspected literals; values_omitted counts the rest inspected. matched lists up to eight rows as {value, field, line, span, text}; matched_omitted counts the rest found. Lines start at one. span is [start, end] in bytes of the original line. A matched entity phrase across lines gives one row per nonempty line fragment. text uses the search excerpt.\n\nDecisions keep their status-based follow-up. A deleted target asks update. Kept suspects keep their existing follow-up and fix. Refine and part-supersede reach keeps confirm for nondecisions and can carry matched evidence.\n\nFor supersede or revoke, follow the fix even when the follow-up is confirm. A repin cannot clear a link to a retired decision. A fix write reports a retained link in consequences, even before the replacement lands. on_change remains the tension delta.\n\nAnswer each consequence before proposing: change the block, or say why it stays. Consequences are advice; the gate does not check the answers yet. A write that creates content blocks also lists vector_neighbors, which are not consequences: up to three similar blocks {for, block, score, words, links, doc} for each of its first ten created content blocks, with vector_neighbors_skipped counting the created blocks it did not score.";

/// The signing topic of `rdy_schema` (D-1Z951, D-QVH4N).
pub const SIGNING_DOC: &str = "Signing uses only the caller's SSH agent. Accepted key types are ssh-ed25519 and sk-ssh-ed25519@openssh.com. signing.sign is never, auto or always; the default is auto. Presence is an authenticated flag, not proof that a person read the act. A UI approval is unsigned; sign it later with rdy_sign or rdy sign. With signing.sign: always, the UI refuses and names rdy approve. An elicited approval signs with the person's key (signing.key) through the caller's SSH agent, with no relay.";

/// The description of `rdy_dispute` (D-ZWP7Q "Disputes", n-C38NH): its three forms and its rules.
pub const DISPUTE_DOC: &str = "Open, resolve and list disputes of landings. {op: \"open\", landing, reason, evidence?, question?, session_ref?} opens a dispute on a landing; the reason holds 1 to 2000 characters. {op: \"resolve\", dispute, outcome, correction?, evidence?, question?, session_ref?} resolves one: outcome is upheld, dismissed or withdrawn, only the person who opened it withdraws it, and only upheld may name a correcting landing. {op: \"list\", landing?, open?} lists the disputes with their state, oldest first. Open and resolve are a person's acts: relay the person's words with evidence, or an agent session gets E_PERMISSION. The act runs as the person, and the reply names relayed_by and the answer record. Open and resolve return the record and its id. A landing may hold more than one open dispute. A dispute shows on the landing and never blocks one.";

/// The description of `rdy_policy` (D-ZWP7Q, O20, n-14CW0): the one op and what it writes.
pub const POLICY_DOC: &str = "Start the authority policy. {op: \"init\", doc, view?} writes, in the view, one proposed decision, \"Adopt the <pack> authority policy\", and the policy block from the engine's template, the only block under doc, which implements the decision. It then proposes the view with a summary, and a person approves it like any proposal. The template accepts nothing by itself: a person adds rules with rdy_write, with implements a decision. doc is required: a doc (path, key or id), not a folder. The project must have no authority policy, in canon or in the view, else E_BAD_INPUT. Reply: {decision, policy, proposal}, with proposal the rdy_propose reply.";

/// The description of `rdy_land` (D-ZWP7Q "The agent's landing act", O14, n-14CW0).
pub const LAND_DOC: &str = "Land a ready version that the authority policy accepts, as an agent session of role writer or reviewer. {proposal} names the version: P-x@n as rdy_propose reports it. Call it when rdy_propose reports policy.verdict accepts. It runs the approval's checks in their order, then reads the verdict stored at propose and never computes one. A version the policy does not accept, or a session actor that matches none of the accepting rule's actors, is E_POLICY_HUMAN: show the card to the person and relay their answer with rdy_answer. A person's session gets E_BAD_INPUT (a person approves) and a reader session E_PERMISSION. A policy, a page under coverage.gate no_lower or a draft that changed after the assessment refuses with E_PROPOSAL_MOVED and a fresh card in corrected. The landing records assurance policy, the policy version and the assessment, and it is never signed. Reply: the landing report rdy approve gives. A version that carries an imported decision status always needs a person. Its card shows Imported after Policy and before the live check verdicts.";

#[cfg(test)]
mod tests {
    use super::INSTRUCTION_DOC;

    #[test]
    fn r67013_instruction_doc_lists_every_selector() {
        // the same forms, in the same order, as the fix of an invalid selector
        let forms = rdy_schema::instruction::SELECTOR_FIX
            .strip_prefix("use ")
            .expect("the fix names the forms to use")
            .replace(", or ", " or ");
        assert!(
            forms.ends_with("path:<glob>, command:<words> or profile:<name>"),
            "{forms}"
        );
        assert!(
            INSTRUCTION_DOC.contains(&format!("each at most 256 bytes: {forms}. ")),
            "{INSTRUCTION_DOC}"
        );
        assert!(
            INSTRUCTION_DOC.contains(
                "The other selectors are hints for the agent; the rules hook uses path: and command: to warn before a covered edit or command."
            ),
            "{INSTRUCTION_DOC}"
        );
        assert!(
            !INSTRUCTION_DOC.contains("never filters"),
            "{INSTRUCTION_DOC}"
        );
    }
}
