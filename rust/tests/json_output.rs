// res.json() writes exactly the bytes serde_json::to_vec() writes, for every kind of value.
//
// The ways it could get them wrong, and the case for each in CASES:
// - a string with characters to escape: quotes, backslashes, control characters (\u0000 to
//   \u001f, with \b \f \n \r \t), DEL, non-ASCII and emoji (which are not escaped): "strings"
// - an object key that needs escaping: "escaped keys"
// - floats: whole numbers (1.0), exponents, negative zero, f32, and NaN and infinity (null):
//   "floats"
// - the extremes of the integers, 128-bit ones included: "integers"
// - empty and nested arrays and objects: "nesting"
// - the four kinds of enum variants: "enums"
// - Option, (), unit, newtype and tuple structs: "structs"
// - a map with numbers or chars as keys (strings in JSON): "number keys"
// - a map with bools, floats or Options as keys (strings in JSON too): "bool keys", "float keys",
//   "option keys"
// - a map whose keys can't be JSON keys (a struct, NaN, None): the same error as serde_json:
//   "struct keys", "NaN keys", "none keys"
// - bytes (an array of numbers) and chars: "bytes and chars"
// - a serde_json::Value, keys in their order: "value"
// - a Serialize impl that fails: res.json() fails too: should_fail_when_the_value_fails
// - a map with unusual keys isn't a reason to serialize the whole value again:
//   should_serialize_a_value_with_unusual_keys_once
mod common;

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{request, serve};
use cpeak::{cpeak, json, Cpeak, CpeakError};
use serde::ser::Error as _;
use serde::{Serialize, Serializer};

#[derive(Serialize)]
enum Shape {
    Point,
    Circle(f64),
    Line(i32, i32),
    Rect { width: u32, height: u32 },
}

// A map with floats as keys (they have no order and no hash, so Rust's own maps don't take them)
struct FloatKeys(&'static [f64]);

impl Serialize for FloatKeys {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(self.0.iter().map(|key| (key, *key as f32)))
    }
}

// Counts how many times it's serialized
struct Counted;

static COUNTED: AtomicUsize = AtomicUsize::new(0);

impl Serialize for Counted {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        COUNTED.fetch_add(1, Ordering::SeqCst);
        serializer.serialize_unit()
    }
}

#[derive(Serialize)]
struct Unit;

#[derive(Serialize)]
struct Meters(f64);

#[derive(Serialize)]
struct Pair(i8, &'static str);

#[derive(Serialize, PartialEq, Eq, PartialOrd, Ord)]
struct KeyStruct {
    a: u8,
}

#[derive(Serialize)]
struct Everything {
    none: Option<u8>,
    some: Option<&'static str>,
    unit: (),
    unit_struct: Unit,
    newtype: Meters,
    tuple_struct: Pair,
    tuple: (u8, bool, &'static str),
}

#[derive(Serialize)]
struct Bytes<'a>(#[serde(serialize_with = "as_bytes")] &'a [u8]);

fn as_bytes<S: Serializer>(bytes: &&[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_bytes(bytes)
}

struct Failing;

impl Serialize for Failing {
    fn serialize<S: Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        Err(S::Error::custom("this value can't be written"))
    }
}

// What serde_json writes for a case, and the value res.json() gets for it
type Case = Box<dyn Fn() -> (Vec<u8>, Box<dyn erased::Json>)>;

// Each case, with its name
fn cases() -> Vec<(&'static str, Case)> {
    fn case<T: Serialize + 'static>(value: impl Fn() -> T + 'static) -> Case {
        Box::new(move || {
            let value = value();
            let expected =
                serde_json::to_vec(&value).unwrap_or_else(|error| error.to_string().into_bytes());
            (expected, Box::new(value))
        })
    }
    vec![
        (
            "strings",
            case(|| {
                let mut all_controls = String::new();
                for code in 0u8..0x20 {
                    all_controls.push(code as char);
                }
                vec![
                    "plain".to_string(),
                    "quote \" backslash \\ slash /".to_string(),
                    all_controls,
                    "\u{7f} del".to_string(),
                    "é ü ñ 中文 😀".to_string(),
                    String::new(),
                    "a".repeat(5000) + "\"",
                ]
            }),
        ),
        (
            "escaped keys",
            case(|| {
                let mut map = BTreeMap::new();
                map.insert("say \"hi\"\n", 1);
                map.insert("plain", 2);
                map
            }),
        ),
        (
            "floats",
            case(|| {
                (
                    vec![
                        1.0,
                        -0.0,
                        0.1,
                        1e300,
                        -2.5e-10,
                        123456.789,
                        f64::NAN,
                        f64::INFINITY,
                    ],
                    vec![1.5f32, f32::MAX, f32::NEG_INFINITY],
                )
            }),
        ),
        (
            "integers",
            case(|| (i64::MIN, u64::MAX, i128::MIN, u128::MAX, -1i8, 255u8, 0i32)),
        ),
        (
            "nesting",
            case(|| {
                json!({
                    "empty_array": [],
                    "empty_object": {},
                    "deep": [[[], [{}]], {"a": [1, {"b": []}]}],
                })
            }),
        ),
        (
            "enums",
            case(|| {
                vec![
                    Shape::Point,
                    Shape::Circle(2.5),
                    Shape::Line(-1, 7),
                    Shape::Rect {
                        width: 3,
                        height: 4,
                    },
                ]
            }),
        ),
        (
            "structs",
            case(|| Everything {
                none: None,
                some: Some("yes"),
                unit: (),
                unit_struct: Unit,
                newtype: Meters(1.25),
                tuple_struct: Pair(-3, "x"),
                tuple: (1, true, "t"),
            }),
        ),
        (
            "number keys",
            case(|| {
                let mut map = BTreeMap::new();
                map.insert(-5i64, "minus five");
                map.insert(10, "ten");
                let mut chars = BTreeMap::new();
                chars.insert('k', 1);
                (map, chars, HashMap::from([(7u128, true)]))
            }),
        ),
        (
            "bool keys",
            case(|| BTreeMap::from([(true, 1), (false, 2)])),
        ),
        (
            "float keys",
            case(|| FloatKeys(&[1.5, -2.0, 0.1, 1e300, -0.0])),
        ),
        (
            "option keys",
            case(|| BTreeMap::from([(Some("a"), 1), (Some("b"), 2)])),
        ),
        (
            "struct keys",
            case(|| BTreeMap::from([(KeyStruct { a: 1 }, 1)])),
        ),
        ("NaN keys", case(|| FloatKeys(&[1.5, f64::NAN]))),
        (
            "none keys",
            case(|| BTreeMap::from([(None::<u8>, 1), (Some(2), 2)])),
        ),
        (
            "bytes and chars",
            case(|| (Bytes(&[0, 1, 255]), 'a', '"', '\u{1}', 'ß')),
        ),
        (
            "value",
            case(|| {
                json!({
                    "zebra": 1,
                    "apple": [true, false, null, 1.5, -3, "s\"t"],
                    "mango": { "b": "\u{0}", "a": 18446744073709551615u64 },
                })
            }),
        ),
    ]
}

// A way to keep values of different types in one list and still call res.json() on them
mod erased {
    pub trait Json {
        fn send(&self, res: &mut cpeak::CpeakResponse) -> Result<(), cpeak::CpeakError>;
    }

    impl<T: serde::Serialize> Json for T {
        fn send(&self, res: &mut cpeak::CpeakResponse) -> Result<(), cpeak::CpeakError> {
            res.json(self)
        }
    }
}

fn app() -> Cpeak {
    let mut server = cpeak();
    server.route("get", "/case/:index", async |req, res| {
        let index: usize = req.params["index"].parse().unwrap();
        let (_, make) = &cases()[index];
        let (_, value) = make();
        value.send(res)
    });
    server.route("get", "/failing", async |_req, res| res.json(Failing));
    server.route("get", "/counted", async |_req, res| {
        res.json((Counted, BTreeMap::from([(true, 1)]), FloatKeys(&[0.5])))
    });
    server.handle_err(async |error: CpeakError, _req, res| {
        res.status(500).end(format!("failed: {}", error.message))
    });
    server
}

#[test]
fn should_write_the_same_json_as_serde_json() {
    let port = serve(app);
    for (index, (name, make)) in cases().iter().enumerate() {
        let (expected, _) = make();
        let response = request(port, "GET", &format!("/case/{index}")).send();
        let expected_text = String::from_utf8_lossy(&expected).into_owned();
        if response.status == 200 {
            assert_eq!(response.text(), expected_text, "case {name}");
        } else {
            // serde_json couldn't write it either
            assert!(
                serde_json::from_slice::<serde_json::Value>(&expected).is_err(),
                "case {name}: {} but serde_json wrote {expected_text}",
                response.text()
            );
        }
    }
}

#[test]
fn should_serialize_a_value_with_unusual_keys_once() {
    let response = request(serve(app), "GET", "/counted").send();
    assert_eq!(response.text(), r#"[null,{"true":1},{"0.5":0.5}]"#);
    assert_eq!(COUNTED.load(Ordering::SeqCst), 1);
}

#[test]
fn should_fail_when_the_value_fails() {
    let port = serve(app);
    let response = request(port, "GET", "/failing").send();
    assert_eq!(response.status, 500);
    assert!(
        response.text().contains("this value can't be written"),
        "{}",
        response.text()
    );
}
