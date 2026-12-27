//! The [Hierarchical Documents design recipe](https://apple.github.io/foundationdb/hierarchical-documents.html):
//! JSON-like documents, stored one key per leaf, so that any subdocument can be
//! read without reading the whole document.
//!
//! A document is a tree of objects (string keys), arrays and scalar leaves. It
//! is flattened into one FoundationDB key per path from the root to a leaf,
//! `subspace / id / step / step / ...` (tuple-encoded), and the key's value is
//! the leaf, packed as a one-element tuple. An object step is the key's string,
//! an array step is the element's index, so tuple order keeps the paths of one
//! subdocument next to each other, arrays in order: any subdocument, the whole
//! document included, is one range read.
//!
//! An empty object or array has no leaf, so it gets a marker step instead, the
//! integer [`EMPTY_OBJECT`] (-2) or [`EMPTY_ARRAY`] (-1), with a nil value. This
//! is the layout of the official Python recipe. Array indices are never
//! negative and object steps are strings, so a marker can't be mistaken for
//! either.
//!
//! Two differences with the Python recipe:
//! - `insert` clears the document first, so replacing a document leaves no
//!   stale leaves of the old one behind.
//! - The id is not written into the document (Python adds a `doc_id` key).

use std::collections::BTreeMap;
use std::fmt;

use foundationdb::tuple::{Element, Subspace};
use foundationdb::{Database, FdbBindingError, RangeOption, Transaction};
use futures::TryStreamExt;

/// The step that stands for an empty object.
const EMPTY_OBJECT: i64 = -2;
/// The step that stands for an empty array.
const EMPTY_ARRAY: i64 = -1;

/// A document, or a part of one.
#[derive(Clone, Debug, PartialEq)]
enum Doc {
    Null,
    Bool(bool),
    Int(i64),
    Double(f64),
    String(String),
    Array(Vec<Doc>),
    /// Keys come back in tuple order, the byte order of their UTF-8, which is
    /// also the order of `String`.
    Object(BTreeMap<String, Doc>),
}

/// One step of a path into a document.
#[derive(Clone, Copy, Debug)]
enum Step<'a> {
    /// Enter the value of this key of an object.
    Key(&'a str),
    /// Enter the element at this index of an array.
    Index(usize),
}

impl Step<'_> {
    fn element(self) -> Element<'static> {
        match self {
            Step::Key(key) => Element::String(key.to_owned().into()),
            Step::Index(index) => Element::Int(index as i64),
        }
    }
}

/// The documents stored in a subspace, which they own: nothing else should
/// write there.
struct Documents {
    subspace: Subspace,
}

impl Documents {
    fn new(subspace: Subspace) -> Self {
        Self { subspace }
    }

    /// Store `doc` as document `id`, replacing what `id` held. Only writes, so
    /// it never conflicts.
    fn insert(&self, trx: &Transaction, id: i64, doc: &Doc) {
        self.delete(trx, id);
        self.write(trx, &mut vec![Element::Int(id)], doc);
    }

    /// Store `doc` under a new random id, and return the id. Reads the range of
    /// the id to check that it is free, so two transactions that pick the same
    /// id conflict and one of them retries.
    async fn insert_new(&self, trx: &Transaction, doc: &Doc) -> Result<i64, FdbBindingError> {
        loop {
            // A non-negative id, so ids sort in numeric order.
            let id = (uuid::Uuid::new_v4().as_u64_pair().0 >> 1) as i64;
            if !self.exists(trx, id).await? {
                self.insert(trx, id, doc);
                return Ok(id);
            }
        }
    }

    /// Document `id`, or `None` when there is none.
    async fn get(&self, trx: &Transaction, id: i64) -> Result<Option<Doc>, FdbBindingError> {
        self.get_at(trx, id, &[]).await
    }

    /// The subdocument of document `id` at `path`, or `None` when nothing is
    /// there. One point read when `path` leads to a leaf, plus one range read
    /// otherwise.
    async fn get_at(
        &self,
        trx: &Transaction,
        id: i64,
        path: &[Step<'_>],
    ) -> Result<Option<Doc>, FdbBindingError> {
        let mut prefix = vec![Element::Int(id)];
        prefix.extend(path.iter().map(|step| step.element()));

        // The range of a prefix leaves out the prefix itself, where a leaf
        // lives: read it first.
        if let Some(leaf) = trx.get(&self.subspace.pack(&prefix), false).await? {
            return Ok(Some(decode_leaf(&leaf)?));
        }

        let root = self.subspace.subspace(&prefix);
        let kvs: Vec<_> = trx
            .get_ranges_keyvalues(RangeOption::from(root.range()), false)
            .try_collect()
            .await?;
        if kvs.is_empty() {
            return Ok(None);
        }
        let rows = kvs
            .iter()
            .map(|kv| {
                let steps: Vec<Element> =
                    root.unpack(kv.key()).map_err(FdbBindingError::PackError)?;
                Ok((steps, kv.value()))
            })
            .collect::<Result<Vec<_>, FdbBindingError>>()?;
        Ok(Some(build(&rows, 0)?))
    }

    /// Whether document `id` exists. A normal read: it conflicts with writes to
    /// the document.
    async fn exists(&self, trx: &Transaction, id: i64) -> Result<bool, FdbBindingError> {
        if trx.get(&self.subspace.pack(&id), false).await?.is_some() {
            return Ok(true);
        }
        let first = trx
            .get_range(
                &RangeOption {
                    limit: Some(1),
                    ..RangeOption::from(self.subspace.subspace(&id).range())
                },
                1,
                false,
            )
            .await?;
        Ok(!first.is_empty())
    }

    /// Remove document `id`. Only clears, so it never conflicts.
    fn delete(&self, trx: &Transaction, id: i64) {
        // A scalar document is the key `(id)` itself, outside the range of `(id)`.
        trx.clear(&self.subspace.pack(&id));
        trx.clear_subspace_range(&self.subspace.subspace(&id));
    }

    /// Write one key per leaf of `doc`, each under `path` followed by the
    /// steps to that leaf.
    fn write(&self, trx: &Transaction, path: &mut Vec<Element<'static>>, doc: &Doc) {
        match doc {
            Doc::Array(items) if items.is_empty() => self.write_marker(trx, path, EMPTY_ARRAY),
            Doc::Object(entries) if entries.is_empty() => {
                self.write_marker(trx, path, EMPTY_OBJECT)
            }
            Doc::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    path.push(Element::Int(index as i64));
                    self.write(trx, path, item);
                    path.pop();
                }
            }
            Doc::Object(entries) => {
                for (key, value) in entries {
                    path.push(Element::String(key.clone().into()));
                    self.write(trx, path, value);
                    path.pop();
                }
            }
            scalar => trx.set(&self.subspace.pack(path), &encode_leaf(scalar)),
        }
    }

    fn write_marker(&self, trx: &Transaction, path: &mut Vec<Element<'static>>, marker: i64) {
        path.push(Element::Int(marker));
        trx.set(&self.subspace.pack(path), &encode_leaf(&Doc::Null));
        path.pop();
    }
}

/// Rebuild the subdocument of `rows`, whose steps share their first `depth`
/// elements and which come in key order. Each object key or array index is
/// one run of rows with the same step at `depth`.
fn build(rows: &[(Vec<Element>, &[u8])], depth: usize) -> Result<Doc, FdbBindingError> {
    let (first_steps, first_value) = &rows[0];
    if first_steps.len() == depth {
        if rows.len() != 1 {
            return Err(invalid("a leaf has children"));
        }
        return decode_leaf(first_value);
    }
    if first_steps.len() == depth + 1 && rows.len() == 1 {
        match first_steps[depth] {
            Element::Int(EMPTY_OBJECT) => return Ok(Doc::Object(BTreeMap::new())),
            Element::Int(EMPTY_ARRAY) => return Ok(Doc::Array(Vec::new())),
            _ => {}
        }
    }

    let is_array = match &first_steps[depth] {
        Element::Int(index) if *index >= 0 => true,
        Element::String(_) => false,
        _ => return Err(invalid("a step is neither a key nor an index")),
    };
    let mut items = Vec::new();
    let mut entries = BTreeMap::new();
    let mut start = 0;
    while start < rows.len() {
        let step = &rows[start].0[depth];
        let stop = start
            + rows[start..]
                .iter()
                .take_while(|(steps, _)| &steps[depth] == step)
                .count();
        let value = build(&rows[start..stop], depth + 1)?;
        match step {
            Element::Int(index) if is_array && *index == items.len() as i64 => items.push(value),
            Element::String(key) if !is_array => {
                entries.insert(key.to_string(), value);
            }
            _ => return Err(invalid("an object and an array share a path")),
        }
        start = stop;
    }
    Ok(if is_array {
        Doc::Array(items)
    } else {
        Doc::Object(entries)
    })
}

/// A leaf, packed as a one-element tuple.
fn encode_leaf(leaf: &Doc) -> Vec<u8> {
    let element = match leaf {
        Doc::Bool(b) => Element::Bool(*b),
        Doc::Int(i) => Element::Int(*i),
        Doc::Double(d) => Element::Double(*d),
        Doc::String(s) => Element::String(s.as_str().into()),
        _ => Element::Nil,
    };
    foundationdb::tuple::pack(&(element,))
}

fn decode_leaf(value: &[u8]) -> Result<Doc, FdbBindingError> {
    let (element,): (Element,) =
        foundationdb::tuple::unpack(value).map_err(FdbBindingError::PackError)?;
    Ok(match element {
        Element::Nil => Doc::Null,
        Element::Bool(b) => Doc::Bool(b),
        Element::Int(i) => Doc::Int(i),
        Element::Double(d) => Doc::Double(d),
        Element::String(s) => Doc::String(s.into_owned()),
        _ => return Err(invalid("a leaf is not a scalar")),
    })
}

/// Data under the documents' subspace that no document could have written.
#[derive(Debug)]
struct InvalidDocument(&'static str);

impl fmt::Display for InvalidDocument {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid document: {}", self.0)
    }
}

impl std::error::Error for InvalidDocument {}

fn invalid(reason: &'static str) -> FdbBindingError {
    FdbBindingError::CustomError(Box::new(InvalidDocument(reason)))
}

fn object<const N: usize>(entries: [(&str, Doc); N]) -> Doc {
    Doc::Object(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
    )
}

fn string(s: &str) -> Doc {
    Doc::String(s.to_owned())
}

#[tokio::main]
async fn main() -> Result<(), FdbBindingError> {
    foundationdb::boot().expect("failed to initialize FoundationDB");
    let db = Database::new(None)?;

    let docs = Documents::new(Subspace::all().subspace(&"hierarchical-documents-example"));
    let docs = &docs;

    // The document of the Python recipe's smoke test, plus a few more types.
    let users = object([(
        "user",
        object([
            (
                "jones",
                object([
                    ("friend_of", string("smith")),
                    (
                        "group",
                        Doc::Array(vec![string("sales"), string("service")]),
                    ),
                ]),
            ),
            (
                "smith",
                object([
                    ("friend_of", string("jones")),
                    ("group", Doc::Array(vec![string("dev"), string("research")])),
                    ("age", Doc::Int(42)),
                    ("score", Doc::Double(0.5)),
                    ("admin", Doc::Bool(false)),
                    ("manager", Doc::Null),
                    ("tags", Doc::Array(vec![])),
                    ("settings", object([])),
                ]),
            ),
        ]),
    )]);
    let users = &users;

    let id = db
        .run(|trx, _maybe_committed| async move {
            trx.clear_subspace_range(&docs.subspace);
            docs.insert_new(&trx, users).await
        })
        .await?;
    println!("inserted document {id}");

    // The whole document is one range read, and comes back identical.
    let whole = db
        .run(|trx, _maybe_committed| async move { docs.get(&trx, id).await })
        .await?;
    assert_eq!(whole.as_ref(), Some(users));

    // A subdocument is a range read over its prefix.
    let groups = db
        .run(|trx, _maybe_committed| async move {
            docs.get_at(
                &trx,
                id,
                &[Step::Key("user"), Step::Key("smith"), Step::Key("group")],
            )
            .await
        })
        .await?;
    println!("groups of smith: {groups:?}");
    assert_eq!(
        groups,
        Some(Doc::Array(vec![string("dev"), string("research")]))
    );

    // A leaf is a point read, empty containers survive the round trip, and a
    // missing path is `None`.
    let (second_group, settings, missing) = db
        .run(|trx, _maybe_committed| async move {
            let smith = [Step::Key("user"), Step::Key("smith")];
            Ok::<_, FdbBindingError>((
                docs.get_at(
                    &trx,
                    id,
                    &[smith[0], smith[1], Step::Key("group"), Step::Index(1)],
                )
                .await?,
                docs.get_at(&trx, id, &[smith[0], smith[1], Step::Key("settings")])
                    .await?,
                docs.get_at(&trx, id, &[smith[0], Step::Key("brown")])
                    .await?,
            ))
        })
        .await?;
    assert_eq!(second_group, Some(string("research")));
    assert_eq!(settings, Some(object([])));
    assert_eq!(missing, None);

    // Replacing a document leaves nothing of the old one behind.
    let replacement = Doc::Array(vec![Doc::Int(1), string("two")]);
    let replacement = &replacement;
    let replaced = db
        .run(|trx, _maybe_committed| async move {
            docs.insert(&trx, id, replacement);
            docs.get(&trx, id).await
        })
        .await?;
    println!("document {id} after replacing it: {replaced:?}");
    assert_eq!(replaced.as_ref(), Some(replacement));

    // So does deleting it, scalar documents included.
    let (gone, scalar) = db
        .run(|trx, _maybe_committed| async move {
            docs.delete(&trx, id);
            docs.insert(&trx, id ^ 1, &Doc::Int(7));
            Ok::<_, FdbBindingError>((docs.exists(&trx, id).await?, docs.get(&trx, id ^ 1).await?))
        })
        .await?;
    assert!(!gone);
    assert_eq!(scalar, Some(Doc::Int(7)));

    Ok(())
}
