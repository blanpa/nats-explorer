//! CEL expressions over messages: the payload filter of the subject tree, the
//! history endpoints and the alert rules.
//!
//! An expression sees `subject`, `payload` (the JSON document, or the text),
//! `raw`, `kind`, `headers` (first value per name), `size`, `timestamp`,
//! `reply`, `valid` and `violations`. Everything is resolved on first use, so
//! what an expression does not mention costs nothing.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, OnceLock};

use cel::common::ast::{Expr, IdedExpr, LiteralValue};
use cel::common::types::{CelBool, CelInt, CelString};
use cel::common::value::{CowVal, Val};
use cel::context::VariableResolver;
use cel::{Context, Env, Value};
use parking_lot::{Mutex, RwLock};

use crate::message::{Headers, Kind, NatsMessage, Record, SchemaVerdict};

static ENV: LazyLock<Arc<Env>> = LazyLock::new(|| {
    let mut env = Env::stdlib();
    env.add_extension(cel::extensions::strings)
        .expect("strings extension registers once");
    env.add_extension(cel::extensions::math)
        .expect("math extension registers once");
    Arc::new(env)
});

#[derive(Debug)]
pub struct Program {
    pub expr: String,
    program: cel::Program,
}

const CACHE_MAX: usize = 256;
static CACHE: LazyLock<Mutex<HashMap<String, Arc<Program>>>> = LazyLock::new(Default::default);

/// Parses and checks an expression; the result must be a boolean. Compiled
/// programs are cached by their text.
pub fn compile(expr: &str) -> Result<Arc<Program>, String> {
    if let Some(p) = CACHE.lock().get(expr) {
        return Ok(p.clone());
    }
    let program = ENV.compile(expr).map_err(|e| e.to_string())?;
    let ty = Checker::default().check(program.expression())?;
    if !matches!(ty, Type::Bool | Type::Dyn) {
        return Err(format!(
            "expression must yield true or false, not {}",
            ty.name()
        ));
    }
    let p = Arc::new(Program {
        expr: expr.to_string(),
        program,
    });
    let mut cache = CACHE.lock();
    if cache.len() >= CACHE_MAX {
        cache.clear();
    }
    cache.insert(expr.to_string(), p.clone());
    Ok(p)
}

/// Compiles an optional expression; blank text is no filter.
pub fn compile_opt(expr: &str) -> Result<Option<Arc<Program>>, String> {
    match expr.trim() {
        "" => Ok(None),
        e => compile(e).map(Some),
    }
}

// ---------------------------------------------------------------- checking

/// The interpreter has no type checker, and without one a typo compiles and
/// then matches nothing. This covers what a person gets wrong: unknown names,
/// unknown functions, and operators between types that never go together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Type {
    Bool,
    Int,
    Uint,
    Double,
    Str,
    Bytes,
    List,
    Map,
    Null,
    Dyn,
}

impl Type {
    fn name(self) -> &'static str {
        match self {
            Type::Bool => "bool",
            Type::Int => "int",
            Type::Uint => "uint",
            Type::Double => "double",
            Type::Str => "string",
            Type::Bytes => "bytes",
            Type::List => "list",
            Type::Map => "map",
            Type::Null => "null",
            Type::Dyn => "dyn",
        }
    }

    fn numeric(self) -> bool {
        matches!(self, Type::Int | Type::Uint | Type::Double)
    }
}

fn variable_type(name: &str) -> Option<Type> {
    Some(match name {
        "subject" | "raw" | "kind" | "reply" => Type::Str,
        "payload" => Type::Dyn,
        "headers" => Type::Map,
        "size" | "timestamp" => Type::Int,
        "valid" => Type::Bool,
        "violations" => Type::List,
        _ => return None,
    })
}

#[derive(Default)]
struct Checker {
    scope: Vec<(String, Type)>,
}

impl Checker {
    fn check(&mut self, e: &IdedExpr) -> Result<Type, String> {
        match &e.expr {
            Expr::Unspecified => Ok(Type::Dyn),
            Expr::Literal(l) => Ok(match l {
                LiteralValue::Boolean(_) => Type::Bool,
                LiteralValue::Bytes(_) => Type::Bytes,
                LiteralValue::Double(_) => Type::Double,
                LiteralValue::Int(_) => Type::Int,
                LiteralValue::Null => Type::Null,
                LiteralValue::String(_) => Type::Str,
                LiteralValue::UInt(_) => Type::Uint,
            }),
            Expr::Ident(name) => {
                if let Some((_, t)) = self.scope.iter().rev().find(|(n, _)| n == name) {
                    return Ok(*t);
                }
                if let Some(t) = variable_type(name) {
                    return Ok(t);
                }
                // Type names are values in CEL: `type(x) == int`.
                if ENV_TYPES.contains(name.as_str()) {
                    return Ok(Type::Dyn);
                }
                Err(format!("undeclared reference to '{name}'"))
            }
            Expr::Select(s) => {
                let t = self.check(&s.operand)?;
                if !matches!(t, Type::Map | Type::Dyn) {
                    return Err(format!(
                        "type '{}' does not support field selection",
                        t.name()
                    ));
                }
                Ok(match (s.test, t) {
                    (true, _) => Type::Bool,
                    // The only typed map is `headers`.
                    (false, Type::Map) if is_headers(&s.operand) => Type::Str,
                    _ => Type::Dyn,
                })
            }
            Expr::List(l) => {
                for x in &l.elements {
                    self.check(x)?;
                }
                Ok(Type::List)
            }
            Expr::Map(m) => {
                for entry in &m.entries {
                    if let cel::common::ast::EntryExpr::MapEntry(e) = &entry.expr {
                        self.check(&e.key)?;
                        self.check(&e.value)?;
                    }
                }
                Ok(Type::Map)
            }
            Expr::Struct(s) => Err(format!("undeclared reference to '{}'", s.type_name)),
            Expr::Comprehension(c) => {
                let range = self.check(&c.iter_range)?;
                if !matches!(range, Type::List | Type::Map | Type::Dyn) {
                    return Err(format!(
                        "expression of type '{}' cannot be range of a comprehension",
                        range.name()
                    ));
                }
                let init = self.check(&c.accu_init)?;
                let depth = self.scope.len();
                let item = match &c.iter_range.expr {
                    Expr::Ident(n) if n == "violations" || n == "headers" => Type::Str,
                    _ => Type::Dyn,
                };
                self.scope.push((c.accu_var.clone(), init));
                self.scope.push((c.iter_var.clone(), item));
                if let Some(v) = &c.iter_var2 {
                    self.scope.push((v.clone(), Type::Dyn));
                }
                self.check(&c.loop_cond)?;
                self.check(&c.loop_step)?;
                let result = self.check(&c.result)?;
                self.scope.truncate(depth);
                Ok(result)
            }
            Expr::Call(c) => {
                let target = match &c.target {
                    Some(t) => Some(self.check(t)?),
                    None => None,
                };
                let args = c
                    .args
                    .iter()
                    .map(|a| self.check(a))
                    .collect::<Result<Vec<_>, _>>()?;
                check_call(&c.func_name, target, &args, c.args.first())
            }
        }
    }
}

fn is_headers(e: &IdedExpr) -> bool {
    matches!(&e.expr, Expr::Ident(n) if n == "headers")
}

static ENV_TYPES: LazyLock<BTreeSet<&str>> = LazyLock::new(|| {
    [
        "bool",
        "int",
        "uint",
        "double",
        "string",
        "bytes",
        "list",
        "map",
        "null_type",
        "type",
    ]
    .into()
});

fn check_call(
    name: &str,
    target: Option<Type>,
    args: &[Type],
    first: Option<&IdedExpr>,
) -> Result<Type, String> {
    use Type::*;
    let mismatch = || {
        let list: Vec<_> = target.iter().chain(args).map(|t| t.name()).collect();
        Err(format!(
            "found no matching overload for '{name}' applied to '({})'",
            list.join(", ")
        ))
    };
    let known = |t: Type| t != Dyn;
    match (name, args) {
        ("_&&_" | "_||_", [a, b]) => {
            if [a, b].iter().any(|t| !matches!(t, Bool | Dyn)) {
                return mismatch();
            }
            Ok(Bool)
        }
        ("!_", [a]) => {
            if matches!(a, Bool | Dyn) {
                Ok(Bool)
            } else {
                mismatch()
            }
        }
        ("@not_strictly_false", _) => Ok(Bool),
        ("_?_:_", [c, a, b]) => {
            if !matches!(c, Bool | Dyn) {
                return mismatch();
            }
            Ok(if a == b { *a } else { Dyn })
        }
        ("_==_" | "_!=_", [a, b]) => {
            if known(*a) && known(*b) && a != b && !(a.numeric() && b.numeric()) {
                return mismatch();
            }
            Ok(Bool)
        }
        ("_<_" | "_<=_" | "_>_" | "_>=_", [a, b]) => {
            let comparable = |t: &Type| !matches!(t, List | Map | Null);
            if !comparable(a) || !comparable(b) {
                return mismatch();
            }
            if known(*a) && known(*b) && a != b && !(a.numeric() && b.numeric()) {
                return mismatch();
            }
            Ok(Bool)
        }
        ("_+_" | "_-_" | "_*_" | "_/_" | "_%_", [a, b]) => {
            let allowed = |t: &Type| match t {
                Dyn => true,
                Str | Bytes | List => name == "_+_",
                Double => name != "_%_",
                t => t.numeric(),
            };
            if !allowed(a) || !allowed(b) || (known(*a) && known(*b) && a != b) {
                return mismatch();
            }
            Ok(if known(*a) { *a } else { *b })
        }
        ("-_", [a]) => {
            if matches!(a, Int | Double | Dyn) {
                Ok(*a)
            } else {
                mismatch()
            }
        }
        ("@in", [_, b]) => {
            if matches!(b, List | Map | Dyn) {
                Ok(Bool)
            } else {
                mismatch()
            }
        }
        ("_[_]", [a, _]) => match a {
            Map if first.is_some_and(is_headers) => Ok(Str),
            List if first
                .is_some_and(|e| matches!(&e.expr, Expr::Ident(n) if n == "violations")) =>
            {
                Ok(Str)
            }
            List | Map | Dyn => Ok(Dyn),
            _ => mismatch(),
        },
        _ => {
            let member = target.is_some();
            if name.starts_with("math.@") {
                return Ok(Dyn);
            }
            let Some(decl) = ENV.function(name) else {
                return Err(format!("undeclared reference to '{name}'"));
            };
            let _ = decl;
            let strings = |ok: Type| match target {
                Some(Str | Dyn) => {
                    if args.iter().all(|a| matches!(a, Str | Dyn)) {
                        Ok(ok)
                    } else {
                        mismatch()
                    }
                }
                _ if !member => Ok(ok),
                _ => mismatch(),
            };
            match name {
                "contains" | "startsWith" | "endsWith" | "matches" => strings(Bool),
                "lowerAscii" | "upperAscii" | "trim" | "replace" | "substring" | "charAt"
                | "reverse" => match target {
                    Some(Str | Dyn) => Ok(Str),
                    _ => mismatch(),
                },
                "size" => match target.or(args.first().copied()) {
                    Some(Str | Bytes | List | Map | Dyn) => Ok(Int),
                    _ => mismatch(),
                },
                "int" => Ok(Int),
                "uint" => Ok(Uint),
                "double" => Ok(Double),
                "string" | "join" => Ok(Str),
                "bool" => Ok(Bool),
                "bytes" => Ok(Bytes),
                "split" => Ok(List),
                "indexOf" | "lastIndexOf" => Ok(Int),
                _ => Ok(Dyn),
            }
        }
    }
}

// ---------------------------------------------------------------- schemas

/// Reports how a payload differs from the schema pinned for its subject, and
/// the pattern it was pinned under; an empty pattern means nothing is pinned.
/// Without a payload it only answers which schema would judge the subject.
pub type SchemaChecker = dyn Fn(&str, Kind, Option<&[u8]>) -> (Vec<String>, String) + Send + Sync;

/// Process-wide because the pinned schemas are: every expression judges a
/// message against the same reference.
static CHECKER: RwLock<Option<Arc<SchemaChecker>>> = RwLock::new(None);

pub fn set_schema_checker(f: Option<Arc<SchemaChecker>>) {
    *CHECKER.write() = f;
}

pub fn check_schema(subject: &str, kind: Kind, payload: Option<&[u8]>) -> (Vec<String>, String) {
    let checker = CHECKER.read().clone();
    match checker {
        Some(f) => f(subject, kind, payload),
        None => Default::default(),
    }
}

/// Marks browser messages with how they stand against the pinned schema, by
/// the same judgement `!valid` makes in an expression.
pub fn annotate(msgs: &mut [NatsMessage]) {
    let Some(check) = CHECKER.read().clone() else {
        return;
    };
    for m in msgs {
        let (violations, pattern) = check(&m.subject, m.payload_type, Some(m.payload.as_bytes()));
        if !pattern.is_empty() {
            m.schema = Some(SchemaVerdict {
                valid: violations.is_empty(),
                violations,
                pattern,
            });
        }
    }
}

// ---------------------------------------------------------------- evaluation

/// One evaluation's variables, each produced at most once.
struct Activation<'a> {
    subject: &'a str,
    reply: &'a str,
    size: usize,
    timestamp: i64,
    kind: Box<dyn Fn() -> Kind + Send + Sync + 'a>,
    text: Box<dyn Fn() -> String + Send + Sync + 'a>,
    data: &'a [u8],
    headers: Option<&'a Headers>,
    raw_val: OnceLock<String>,
    payload_val: OnceLock<Box<dyn Val>>,
    headers_val: OnceLock<Box<dyn Val>>,
    violations: OnceLock<Vec<String>>,
    violations_val: OnceLock<Box<dyn Val>>,
}

fn boxed(v: Value) -> Box<dyn Val> {
    // Only values without a CEL form fail, and JSON has none of those.
    match v.try_into() {
        Ok(v) => v,
        Err(_) => Box::new(cel::common::types::CelNull),
    }
}

impl<'a> Activation<'a> {
    fn of_record(r: &'a Record) -> Self {
        Activation {
            subject: &r.subject,
            reply: &r.reply,
            size: r.data.len(),
            timestamp: r.timestamp,
            kind: Box::new(|| r.kind()),
            text: Box::new(|| r.text()),
            data: &r.data,
            headers: Some(&r.headers),
            raw_val: OnceLock::new(),
            payload_val: OnceLock::new(),
            headers_val: OnceLock::new(),
            violations: OnceLock::new(),
            violations_val: OnceLock::new(),
        }
    }

    fn of_message(m: &'a NatsMessage) -> Self {
        Activation {
            subject: &m.subject,
            reply: &m.reply,
            size: m.size,
            timestamp: m.timestamp,
            kind: Box::new(|| m.payload_type),
            text: Box::new(|| m.payload.clone()),
            data: m.payload.as_bytes(),
            headers: m.headers.as_ref(),
            raw_val: OnceLock::new(),
            payload_val: OnceLock::new(),
            headers_val: OnceLock::new(),
            violations: OnceLock::new(),
            violations_val: OnceLock::new(),
        }
    }

    fn raw(&self) -> &str {
        self.raw_val.get_or_init(|| (self.text)())
    }

    fn violations(&self) -> &[String] {
        self.violations
            .get_or_init(|| check_schema(self.subject, (self.kind)(), Some(self.data)).0)
    }
}

/// JSON to CEL. Whole numbers become ints, so `payload.n % 2 == 0` and
/// `payload.code in [3, 4]` work the way people write them.
fn to_cel(v: serde_json::Value) -> Value {
    use serde_json::Value as J;
    match v {
        J::Null => Value::Null,
        J::Bool(b) => Value::Bool(b),
        J::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Value::Int(i),
            (None, Some(f)) if f.fract() == 0.0 && f.abs() < 1e15 => Value::Int(f as i64),
            (None, f) => Value::Float(f.unwrap_or(f64::NAN)),
        },
        J::String(s) => Value::String(Arc::new(s)),
        J::Array(a) => Value::List(Arc::new(a.into_iter().map(to_cel).collect())),
        J::Object(o) => o
            .into_iter()
            .map(|(k, v)| (k, to_cel(v)))
            .collect::<HashMap<String, Value>>()
            .into(),
    }
}

impl VariableResolver for Activation<'_> {
    fn resolve<'b>(&'b self, name: &str) -> Option<CowVal<'b, 'b>> {
        Some(match name {
            "subject" => CowVal::owned(CelString::from(self.subject)),
            "raw" => CowVal::owned(CelString::from(self.raw())),
            "kind" => CowVal::owned(CelString::from((self.kind)().as_str())),
            "reply" => CowVal::owned(CelString::from(self.reply)),
            "size" => CowVal::owned(CelInt::from(self.size as i64)),
            "timestamp" => CowVal::owned(CelInt::from(self.timestamp)),
            "valid" => CowVal::owned(CelBool::from(self.violations().is_empty())),
            "payload" => CowVal::Borrowed(
                self.payload_val
                    .get_or_init(|| {
                        let doc = ((self.kind)() == Kind::Json)
                            .then(|| serde_json::from_slice(self.data).ok())
                            .flatten();
                        boxed(match doc {
                            Some(d) => to_cel(d),
                            None => Value::String(Arc::new(self.raw().to_string())),
                        })
                    })
                    .as_ref(),
            ),
            "headers" => CowVal::Borrowed(
                self.headers_val
                    .get_or_init(|| {
                        let map: HashMap<String, Value> = self
                            .headers
                            .into_iter()
                            .flatten()
                            .filter_map(|(k, v)| {
                                Some((k.clone(), Value::String(Arc::new(v.first()?.clone()))))
                            })
                            .collect();
                        boxed(map.into())
                    })
                    .as_ref(),
            ),
            "violations" => CowVal::Borrowed(
                self.violations_val
                    .get_or_init(|| {
                        let list = self
                            .violations()
                            .iter()
                            .map(|v| Value::String(Arc::new(v.clone())))
                            .collect();
                        boxed(Value::List(Arc::new(list)))
                    })
                    .as_ref(),
            ),
            _ => return None,
        })
    }
}

impl Program {
    /// Runtime errors (a missing field, a type clash on this particular
    /// message) count as no match.
    fn eval(&self, a: &Activation) -> bool {
        let mut ctx = Context::with_env(ENV.clone());
        ctx.set_variable_resolver(a);
        matches!(self.program.execute(&ctx), Ok(Value::Bool(true)))
    }

    pub fn matches(&self, r: &Record) -> bool {
        self.eval(&Activation::of_record(r))
    }

    pub fn matches_message(&self, m: &NatsMessage) -> bool {
        self.eval(&Activation::of_message(m))
    }
}

/// Keeps the messages the program accepts, in order, at most `limit`.
pub fn keep(p: Option<&Program>, mut msgs: Vec<NatsMessage>, limit: usize) -> Vec<NatsMessage> {
    match p {
        None => {
            msgs.truncate(limit);
            msgs
        }
        Some(p) => msgs
            .into_iter()
            .filter(|m| p.matches_message(m))
            .take(limit)
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(subject: &str, payload: &str) -> Record {
        let headers = Headers::from([("Trace".to_string(), vec!["abc".to_string()])]);
        Record::new(
            subject.into(),
            payload.to_string().into(),
            headers,
            "",
            1,
            1000,
        )
    }

    #[test]
    fn compile_rejects() {
        for bad in [
            "payload.temp >",
            "subject + 1",
            "nope(1)",
            r#""a string""#,
            "nope == 1",
            "size.x",
            "subject.nope()",
        ] {
            assert!(compile(bad).is_err(), "{bad} compiled");
        }
        compile("payload.temp > 21").unwrap();
    }

    #[test]
    fn eval() {
        for (expr, subject, payload, want) in [
            (
                "payload.temp > 21",
                "plant.a.temp",
                r#"{"temp": 21.5}"#,
                true,
            ),
            (
                "payload.temp > 21",
                "plant.a.temp",
                r#"{"temp": 20}"#,
                false,
            ),
            (
                "payload.temp > 21",
                "plant.a.temp",
                r#"{"unit": "C"}"#,
                false,
            ),
            ("payload.temp > 21", "plant.a.temp", "not json", false),
            (
                r#"subject.endsWith(".temp") && payload.unit == "C""#,
                "plant.a.temp",
                r#"{"unit": "C"}"#,
                true,
            ),
            (
                r#"subject.startsWith("plant") && has(payload.alarm)"#,
                "plant.b",
                r#"{"alarm": {"code": 3}}"#,
                true,
            ),
            (
                "payload.alarm.code in [3, 4]",
                "plant.b",
                r#"{"alarm": {"code": 3}}"#,
                true,
            ),
            (
                r#"payload.tags.exists(t, t == "hot")"#,
                "plant.b",
                r#"{"tags": ["cold", "hot"]}"#,
                true,
            ),
            (r#"headers["Trace"] == "abc""#, "x", "{}", true),
            (r#"headers["Missing"] == "abc""#, "x", "{}", false),
            (r#"size > 3 && kind == "string""#, "x", "hello", true),
            (r#"raw.contains("ell")"#, "x", "hello", true),
            (r#"payload.matches("^h.*o$")"#, "x", "hello", true),
            ("timestamp == 1000", "x", "{}", true),
            (
                r#"subject.matches("^plant\\.[a-z]+\\.temp$")"#,
                "plant.a.temp",
                "{}",
                true,
            ),
            (
                "payload.values.size() == 2 && math.greatest(payload.values) >= 9",
                "x",
                r#"{"values": [1, 9]}"#,
                true,
            ),
            ("payload.n % 2 == 0", "x", r#"{"n": 4.0}"#, true),
        ] {
            let p = compile(expr).unwrap_or_else(|e| panic!("{expr}: {e}"));
            let r = rec(subject, payload);
            assert_eq!(p.matches(&r), want, "{expr} on {payload}");
            assert_eq!(
                p.matches_message(&r.wire("c")),
                want,
                "wire: {expr} on {payload}"
            );
        }
    }

    #[test]
    fn keep_limits() {
        let p = compile("payload.n % 2 == 0").unwrap();
        let msgs: Vec<_> = (0..10)
            .map(|i| rec("s", &format!(r#"{{"n": {i}}}"#)).wire("c"))
            .collect();
        let kept = keep(Some(&p), msgs.clone(), 3);
        assert_eq!(kept.len(), 3);
        assert_eq!(kept[2].payload, r#"{"n": 4}"#);
        assert_eq!(keep(None, msgs, 4).len(), 4);
    }

    #[test]
    fn cache_reuses() {
        assert!(Arc::ptr_eq(
            &compile("size > 1").unwrap(),
            &compile("size > 1").unwrap()
        ));
    }

    // One test, because the checker is process-wide.
    #[test]
    fn schema_checker() {
        let p = compile("!valid").unwrap();
        assert!(!p.matches(&rec("pin.b", r#"{"v":1}"#)));
        set_schema_checker(Some(Arc::new(|s, _, data| {
            if !s.starts_with("pin.") {
                return Default::default();
            }
            let bad = data.is_some_and(|d| !d.windows(6).any(|w| w == b"\"temp\""));
            let v = if bad {
                vec!["unit: missing".to_string()]
            } else {
                vec![]
            };
            (v, "pin.>".to_string())
        })));
        assert!(p.matches(&rec("pin.b", r#"{"v":1}"#)));
        assert!(!p.matches(&rec("pin.b", r#"{"temp":1}"#)));
        let q = compile(r#"violations.exists(v, v.startsWith("unit"))"#).unwrap();
        assert!(q.matches(&rec("pin.b", r#"{"v":1}"#)));
        let mut msgs = vec![
            rec("pin.a", r#"{"temp":1}"#).wire(""),
            rec("pin.a", "{}").wire(""),
            rec("other", "{}").wire(""),
        ];
        annotate(&mut msgs);
        assert!(msgs[0].schema.as_ref().unwrap().valid);
        assert!(!msgs[1].schema.as_ref().unwrap().valid);
        assert!(msgs[2].schema.is_none());
        set_schema_checker(None);
    }
}
