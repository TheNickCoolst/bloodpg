//! Runs the statements in `tests/sql` and compares the answers with those of PostgreSQL 17, which `golden.py` has put
//! there. Every file runs twice: in memory, and in a data directory that is opened again at `-- reopen`.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bloodpg::database::{Database, Options};
use bloodpg::encode::push_value;
use bloodpg::exec::QueryResult;
use bloodpg::names::OutCol;
use bloodpg::session::{Session, Settings};
use bloodpg::value::Value;

struct Step {
    line: usize,
    /// The data directory is closed and opened again before this statement.
    reopen: bool,
    session: u8,
    sql: String,
    want: Vec<String>,
}

fn steps(text: &str) -> Vec<Step> {
    let mut out: Vec<Step> = Vec::new();
    let (mut cur, mut reopen): (Option<(usize, String)>, bool) = (None, false);
    for (i, line) in text.lines().enumerate() {
        match &mut cur {
            Some((_, sql)) => {
                sql.push('\n');
                sql.push_str(line);
            }
            None if ["= ", "+ ", "! "].iter().any(|p| line.starts_with(p)) || line == "=" || line == "+" => {
                out.last_mut().expect("an answer follows a statement").want.push(line.to_owned());
                continue;
            }
            None if line.trim().is_empty() || line.starts_with("--") => {
                reopen |= line == "-- reopen";
                continue;
            }
            None => cur = Some((i + 1, line.to_owned())),
        }
        // A semicolon between `$$` and `$$` belongs to the body of a function.
        let open = cur.as_ref().is_some_and(|c| c.1.matches("$$").count() % 2 == 1);
        if line.trim_end().ends_with(';')
            && !open
            && let Some((line, sql)) = cur.take()
        {
            let sql = sql.trim_end().trim_end_matches(';');
            let (session, sql) = match sql.as_bytes() {
                [n @ b'1'..=b'9', b':', b' ', ..] => (n - b'0', &sql[3..]),
                _ => (1, sql),
            };
            out.push(Step { line, reopen, session, sql: sql.to_owned(), want: Vec::new() });
            reopen = false;
        }
    }
    out
}

fn text_of(v: &Value, c: &OutCol) -> String {
    if v.is_null() {
        return "~".into();
    }
    let mut b = Vec::new();
    push_value(&mut b, v, c.oid, false);
    let s = String::from_utf8_lossy(&b[4..]).replace('\\', "\\\\").replace('\n', "\\n").replace('|', "\\|");
    if s == "~" { "\\~".into() } else { s }
}

fn answer(sql: &str, results: &[QueryResult]) -> Vec<String> {
    let mut out = Vec::new();
    for r in results {
        let of = |row: &Vec<Value>| {
            let cells: Vec<String> = row.iter().zip(&r.cols).map(|(v, c)| text_of(v, c)).collect();
            format!("= {}", cells.join("|"))
        };
        let mut rows: Vec<String> = r.rows.iter().map(of).collect();
        if !sql.to_lowercase().contains("order by") {
            rows.sort();
        }
        out.extend(rows);
        if r.cols.is_empty() || !r.tag.starts_with("SELECT") {
            out.push(format!("+ {}", r.tag).trim_end().to_owned());
        }
    }
    out
}

fn open(dir: Option<&Path>) -> Arc<Database> {
    Arc::new(match dir {
        None => Database::memory("postgres", Options::default()),
        Some(d) => Database::open(d, "postgres", true, Options::default()).expect("the data directory opens"),
    })
}

/// Differences between the answers of bloodpg and those in a file.
fn run(path: &Path, dir: Option<&Path>) -> String {
    let steps = steps(&std::fs::read_to_string(path).expect("the file is there"));
    let mut wrong = String::new();
    let mut db = open(dir);
    let mut sessions: BTreeMap<u8, Session> = BTreeMap::new();
    for s in &steps {
        if dir.is_some() && s.reopen {
            sessions.clear();
            db.close().expect("the data directory is closed");
            drop(db);
            db = open(dir);
        }
        let session = sessions.entry(s.session).or_insert_with(|| {
            let mut new =
                Session::new(Arc::clone(&db), Arc::default(), i32::from(s.session), Settings::new(dir.is_some()));
            new.exec_sql(b"set timezone = 'UTC'").expect("SET works");
            new
        });
        let got = match session.exec_sql(s.sql.as_bytes()) {
            Ok(mut r) => {
                r.iter_mut().for_each(|r| r.show_names(session, &[]));
                answer(&s.sql, &r)
            }
            Err(e) => vec![format!("! {}", e.code)],
        };
        // Of several statements in one message, those before an error have answers of their own.
        let want =
            if got.first().is_some_and(|g| g.starts_with('!')) && s.want.last().is_some_and(|w| w.starts_with('!')) {
                &s.want[s.want.len() - 1..]
            } else {
                &s.want[..]
            };
        if got != want {
            let _ = writeln!(wrong, "line {}: {}", s.line, s.sql.lines().next().unwrap_or(""));
            let pairs = (0..got.len().max(want.len())).map(|i| (want.get(i), got.get(i)));
            for (w, g) in pairs.filter(|(w, g)| w != g).take(4) {
                let show = |x: Option<&String>| x.map_or("(nothing)", String::as_str).to_owned();
                let _ = writeln!(wrong, "    PostgreSQL {}\n    bloodpg    {}", show(w), show(g));
            }
        }
    }
    wrong
}

fn check(name: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/sql").join(name);
    let dir = std::env::temp_dir().join(format!("bloodpg-sql-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut wrong = run(&path, None);
    if wrong.is_empty() {
        wrong = run(&path, Some(&dir));
        if !wrong.is_empty() {
            wrong.insert_str(0, "with a data directory:\n");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(wrong.is_empty(), "{name}\n{wrong}");
}

macro_rules! files {
    ($($test:ident),* $(,)?) => {
        $(#[test]
        fn $test() {
            check(concat!(stringify!($test), ".sql"));
        })*

        #[test]
        fn every_file_has_a_test() {
            let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/sql");
            let known = [$(concat!(stringify!($test), ".sql")),*];
            for f in std::fs::read_dir(dir).expect("the directory is there").flatten() {
                let name = f.file_name().to_string_lossy().into_owned();
                assert!(!name.ends_with(".sql") || known.contains(&name.as_str()), "{name} is not in the list");
            }
        }
    };
}

files!(
    aggregates,
    analytics,
    bulk,
    catalog,
    constraints,
    dates,
    ddl,
    ddl_in_transactions,
    from_blood,
    functions,
    json,
    matviews,
    mistakes,
    paths,
    renames,
    numbers,
    queries,
    routines,
    sets,
    text,
    timezones,
    transactions,
    triggers,
    types,
    views,
    windows,
    with,
    writes,
);
