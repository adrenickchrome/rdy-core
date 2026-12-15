use rdy_schema::PackSet;
use rdy_schema::filter::{self, Field, LinkKind};
use rdy_schema::query::{self, Column, Stage};

fn pack() -> rdy_schema::Pack {
    PackSet::with_builtin().resolve("rdy-standard").unwrap()
}
fn ok(s: &str) -> query::Query {
    query::parse(s, &pack()).unwrap_or_else(|e| panic!("{s:?}: {e}"))
}
fn error(s: &str) -> String {
    query::parse(s, &pack()).unwrap_err().to_string()
}

#[test]
fn qly6_guide_names_all_stages_columns_bounds_and_exceptions() {
    let guide = query::QUERY_GUIDE;
    for word in [
        "where",
        "follow",
        "select",
        "count",
        "distinct",
        "sort",
        "limit",
        "start",
        "follow1",
        "fields.<name>",
        "summary",
        "depth",
        "via",
        "null",
        "reading order",
        "UTF-8",
        "stable",
        "4,000,000",
        "250,000",
        "4,000",
        "16 stages",
        "2,000",
        "3 nested link tests",
        "100,000",
        "proposal:",
        "landing:",
        "tag:",
        "tension",
        "rdy_search",
        "Pack rules",
        "no version number",
        "only grow",
        "no stage",
    ] {
        assert!(guide.contains(word), "query guide lacks {word}");
    }
}

#[test]
fn qly6_each_guide_example_parses() {
    for example in [
        "type = decision and status = live | follow in implements | count by start.key | sort count desc | limit 10",
        "path ^= reference and planned = true | follow out decided_by as d | select path id d.id d.key d.status",
        "id = D-W2HXR | follow in references 1..3 | select id path depth via",
        "type = decision | count by status",
    ] {
        assert!(
            query::QUERY_GUIDE.contains(example),
            "missing example {example}"
        );
        ok(example);
    }
}

#[test]
fn qly1_all_stages_have_typed_asts_and_absolute_spans() {
    let q = ok(
        "type = claim | where has key | follow out contains 1..3 as Next | select start.id Next.id Next.fields.Owner | distinct Next.id | sort Next.id desc | limit 3",
    );
    assert_eq!(
        q.filter.expr,
        filter::parse("type = claim", &pack()).unwrap().expr
    );
    assert_eq!(q.filter_span, 0..12);
    assert_eq!(q.stages.len(), 6);
    assert!(matches!(&q.stages[0].value, Stage::Where(_)));
    assert!(
        matches!(&q.stages[1].value, Stage::Follow { kind: LinkKind::Contains, min: 1, max: 3, name, .. } if name.as_str() == "next")
    );
    assert!(
        matches!(&q.stages[2].value, Stage::Select(cols) if cols.len() == 3 && cols[2].value.field == Field::Custom("Owner".into()))
    );
    assert!(matches!(&q.stages[3].value, Stage::Distinct(_)));
    assert!(matches!(&q.stages[4].value, Stage::Sort(_)));
    assert!(matches!(&q.stages[5].value, Stage::Limit(3)));
    for s in &q.stages {
        assert_eq!(
            &q.text
                .chars()
                .skip(s.span.start)
                .take(s.span.end - s.span.start)
                .collect::<String>()[..1],
            "|"
        );
    }
}
#[test]
fn qly1_leading_whitespace_keeps_filter_spans_in_source_characters() {
    let text = "  key = x";
    let no_stage = ok(text);
    assert_eq!(no_stage.filter, filter::parse(text, &pack()).unwrap());
    assert_eq!(no_stage.filter_span, 0..text.chars().count());
    assert!(no_stage.stages.is_empty());

    for (text, expected) in [
        ("  key = x | count", 2..9),
        (" \u{2003}key = x  | count", 2..9),
    ] {
        let q = ok(text);
        assert_eq!(q.filter_span, expected);
        assert_eq!(q.stages.len(), 1);
        assert_eq!(q.filter.text.trim(), "key = x");
        assert_eq!(
            text.chars()
                .skip(q.filter_span.start)
                .take(q.filter_span.end - q.filter_span.start)
                .collect::<String>(),
            "key = x"
        );
    }
}
#[test]
fn qly1_lone_pipe_separator_preserves_filter_values_and_quotes() {
    for text in ["key = a|b", "key = |", "key = \"a | b\"", "key = | | count"] {
        let q = ok(text);
        assert_eq!(
            q.filter.expr,
            filter::parse(
                if text.ends_with(" | count") {
                    "key = |"
                } else {
                    text
                },
                &pack()
            )
            .unwrap()
            .expr
        );
        assert_eq!(q.stages.len(), usize::from(text.ends_with(" | count")));
    }
    assert_eq!(ok("key = a|b | count").stages.len(), 1);
    assert_eq!(ok("key = \"|\" | count").stages.len(), 1);
    assert!(error("(key = a | count)").contains("expected"));
}
#[test]
fn qly1_no_stage_ast_matches_every_existing_filter_case() {
    for text in [
        "key = a",
        "out contains (has key)",
        "planned = true",
        "since >= 1.2.0",
        "fields.Owner = Nick",
        "key = |",
        "not (suspect = true or coverage < 40)",
    ] {
        let q = ok(text);
        let f = filter::parse(text, &pack()).unwrap();
        assert_eq!(q.filter, f);
        assert_eq!(q.needs(), f.needs());
    }
}
#[test]
fn qly1_pack_filters_still_refuse_stages() {
    assert!(filter::parse("type = claim | count", &pack()).is_err());
    assert!(ok("type = claim | count").stages.len() == 1);
}
#[test]
fn qly1_cli_classification_needs_no_pack_and_keeps_filter_errors() {
    assert!(query::classify_stages("type = private | count"));
    assert!(query::classify_stages("out myCustomLink | limit 2"));
    assert!(!query::classify_stages("type = private"));
    assert!(!query::classify_stages("typ = claim"));
    assert!(!query::classify_stages("key = |"));
    assert_eq!(
        filter::parse("typ = claim", &pack())
            .unwrap_err()
            .to_string(),
        "filter: unknown field typ; did you mean type? at column 1"
    );
}
#[test]
fn qly1_keywords_fold_but_values_and_custom_names_keep_case() {
    let q = ok(
        "key = Nick | FoLlOw OUT CONTAINS AS MyName | SeLeCt MyName.fields.Owner | SoRt MyName.fields.Owner DESC",
    );
    assert!(matches!(&q.stages[0].value, Stage::Follow { name, .. } if name.as_str() == "myname"));
    assert!(
        matches!(&q.stages[1].value, Stage::Select(v) if v[0].value.field == Field::Custom("Owner".into()))
    );
    assert!(matches!(&q.stages[2].value, Stage::Sort(v) if v[0].descending));
}
#[test]
fn qly1_names_at_and_past_limits() {
    ok("key = x | follow out contains as A");
    ok(&format!(
        "key = x | follow out contains as {}",
        "A".repeat(32)
    ));
    for name in ["0bad".to_string(), "bad-name".into(), "a".repeat(33)] {
        assert!(
            error(&format!("key = x | follow out contains as {name}"))
                .contains("a name starts with a letter")
        );
    }
    assert!(error("key = x | follow out contains as start").contains("name start is taken"));
    assert!(error("key = x | follow out contains as count").contains("name count is taken"));
    assert!(error("key = x | follow out contains as").contains("expected a name"));
}
#[test]
fn qly1_columns_reuse_field_name_bounds() {
    ok(&format!("key = x | select fields.{}", "A".repeat(64)));
    for name in ["", "a$b", &"a".repeat(65)] {
        assert!(
            error(&format!("key = x | select fields.{name}"))
                .contains("fields.<name> takes a name of 1 to 64")
        );
    }
}
#[test]
fn qly1_query_length_at_and_past_4000() {
    let q = "key = x | select id".to_string();
    let at = format!("{}{}", q, " ".repeat(4000 - q.chars().count()));
    assert_eq!(at.chars().count(), 4000);
    ok(&at);
    assert_eq!(
        error(&(at + "é")),
        "query: the query is longer than 4000 characters at column 1"
    );
}
#[test]
fn qly1_stage_count_at_and_past_16() {
    let base = format!("key = x{}", " | limit 1".repeat(16));
    assert_eq!(ok(&base).stages.len(), 16);
    assert!(error(&(base + " | limit 1")).contains("more than 16 stages at column"));
}
#[test]
fn qly1_filter_bounds_hold_in_start_and_where() {
    let long = |n: usize| format!("key = \"{}\"", "x".repeat(n - 8));
    ok(&format!("{} | count", long(2000)));
    assert!(error(&format!("{} | count", long(2001))).contains("filter is longer than 2000"));
    ok(&format!("key = x | where {}", long(2000)));
    assert!(
        error(&format!("key = x | where {}", long(2001))).contains("filter is longer than 2000")
    );
    let nest = |n| format!("{}key = x{}", "(".repeat(n), ")".repeat(n));
    ok(&format!("key = x | where {}", nest(16)));
    assert!(error(&format!("key = x | where {}", nest(17))).contains("nesting deeper than 16"));
}
#[test]
fn qly1_follow_ranges_at_and_past_limits() {
    for r in ["1..1", "1..3", "3..3"] {
        ok(&format!("key = x | follow out contains {r}"));
    }
    for r in ["0..1", "1..4", "3..2", "1..", "x..2"] {
        assert!(
            error(&format!("key = x | follow out contains {r}"))
                .contains("a range is <min>..<max> with 1 <= min <= max <= 3")
        );
    }
}
#[test]
fn qly1_limit_at_and_past_bounds() {
    for n in ["1", "250000"] {
        ok(&format!("key = x | limit {n}"));
    }
    for n in ["0", "250001", "-1", "999999999999999999999"] {
        let s = format!("key = x | limit {n}");
        let e = query::parse(&s, &pack()).unwrap_err();
        assert_eq!(
            e.to_string(),
            "query: limit takes a whole number from 1 to 250000 at column 17"
        );
        assert_eq!(
            e.fix(),
            "read the query guide in rdy_schema, or run rdy q --help"
        );
    }
}
#[test]
fn qly1_value_stage_validation_matches_the_ruling() {
    let s = "key = x | select count";
    let e = query::parse(s, &pack()).unwrap_err();
    assert_eq!(
        e.to_string(),
        "query: count is a column only after a count stage at column 18"
    );
    assert_eq!(
        e.fix(),
        "read the query guide in rdy_schema, or run rdy q --help"
    );
    assert!(
        error("key = x | select id | where has key")
            .contains("where needs a block; put it before select and count")
    );
    assert!(error("key = x | count | count").contains("count cannot follow select or count"));
    assert!(error("key = x | select id id").contains("column id is repeated"));
    assert!(error("key = x | count | select id").contains("select cannot follow select or count"));
    assert!(matches!(
        ok("key = x | count | sort count")
            .stages
            .last()
            .unwrap()
            .value,
        Stage::Sort(_)
    ));
    let q = ok("suspect = true | where coverage = 50 | select tension");
    let needs = q.needs();
    assert!(needs.suspect && needs.coverage && needs.tension);
    assert!(matches!(
        Column::parse("fields.Owner").unwrap().field,
        Field::Custom(_)
    ));
}

#[test]
fn qly4_computed_summary_is_not_an_authored_summary_field() {
    let computed = Column::parse("Summary").unwrap();
    let authored = Column::parse("fields.summary").unwrap();
    assert_eq!(computed.field, authored.field);
    assert!(computed.computed && !authored.computed);
    assert_ne!(computed, authored);
    assert_eq!(computed.label(), "summary");
    assert_eq!(authored.label(), "fields.summary");
    // an authored name keeps its case, so it is no computed column
    let upper = Column::parse("fields.Summary").unwrap();
    assert!(!upper.computed);
    assert_eq!(upper.label(), "fields.Summary");
    let q = ok("type = claim | follow out contains as t | select t.summary t.fields.summary");
    let Stage::Select(columns) = &q.stages[1].value else {
        panic!("a select stage")
    };
    assert!(columns[0].value.computed && !columns[1].value.computed);
    assert_eq!(columns[0].value.label(), "t.summary");
    assert_eq!(columns[1].value.label(), "t.fields.summary");
}

#[test]
fn qly7_every_syntax_refusal_has_exact_text_fix_and_column() {
    let cases = [
        ("key = x |", "expected a stage", 10),
        ("key = x | bogus", "unknown stage bogus", 11),
        (
            "key = x | selec",
            "unknown stage selec; did you mean select?",
            11,
        ),
        ("key = x | select", "expected a column", 17),
        ("key = x | sort", "expected a column", 15),
        ("key = x | count by", "expected a column", 19),
        (
            "key = x | select count",
            "count is a column only after a count stage",
            18,
        ),
        (
            "key = x | select typo",
            "unknown column typo; did you mean type?",
            18,
        ),
        ("key = x | select zzzzz", "unknown column zzzzz", 18),
        ("key = x | select other.id", "unknown name other", 18),
        (
            "key = x | follow sideways contains",
            "expected in or out",
            18,
        ),
        ("key = x | follow out", "expected a link kind", 21),
        ("key = x | follow out contains as", "expected a name", 33),
        (
            "key = x | follow out contains as 1bad",
            "a name starts with a letter and has 1 to 32 letters, digits or _",
            34,
        ),
        (
            "key = x | follow out contains as start",
            "name start is taken",
            34,
        ),
        (
            "key = x | follow out contains 0..1",
            "a range is <min>..<max> with 1 <= min <= max <= 3",
            31,
        ),
        (
            "key = x | limit 0",
            "limit takes a whole number from 1 to 250000",
            17,
        ),
        (
            "key = x | limit 250001",
            "limit takes a whole number from 1 to 250000",
            17,
        ),
        (
            "key = x | limit -1",
            "limit takes a whole number from 1 to 250000",
            17,
        ),
        (
            "key = x | count | count",
            "count cannot follow select or count",
            19,
        ),
        (
            "key = x | select id | where has key",
            "where needs a block; put it before select and count",
            23,
        ),
        (
            "key = x | select id | follow out contains",
            "follow needs a block; put it before select and count",
            23,
        ),
        ("key = x | select id id", "column id is repeated", 21),
        ("key = x | select id | sort type", "unknown column type", 28),
        ("key = x | count no", "unexpected no", 17),
        (
            "key = x | where typ = claim",
            "unknown field typ; did you mean type?",
            17,
        ),
        ("kéy = x | count", "unknown field kéy; did you mean key?", 1),
        (
            "key = x | where kéy = x",
            "unknown field kéy; did you mean key?",
            17,
        ),
    ];
    for (text, what, column) in cases {
        let e = query::parse(text, &pack()).unwrap_err();
        assert_eq!(
            e.to_string(),
            format!("query: {what} at column {column}"),
            "{text}"
        );
        assert_eq!(
            e.fix(),
            "read the query guide in rdy_schema, or run rdy q --help",
            "{text}"
        );
    }
    let at = format!("key = x{}", " | limit 1".repeat(16));
    let too_many = format!("{at} | limit 1");
    let e = query::parse(&too_many, &pack()).unwrap_err();
    assert_eq!(e.to_string(), "query: more than 16 stages at column 171");
    let too_long = format!("{}é", " ".repeat(4000));
    assert_eq!(
        error(&too_long),
        "query: the query is longer than 4000 characters at column 1"
    );
    assert!(query::parse(&at, &pack()).is_ok());
    assert!(query::parse("key = x | limit 250000", &pack()).is_ok());
}
