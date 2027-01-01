//! Controlled-natural-language (CNL) <-> formula translation (Phase 4).
//!
//! This is a *controlled* natural language: a small, fixed, deterministic
//! grammar, not open-English NLP. No LLMs, no external services.
//!
//! # Grammar (EBNF-ish)
//!
//! ```text
//! sentence   = [ subject copula ] expr [ "." ]   (* and "," between words *)
//! subject    = measure-name          (* ignored; RHS is what we return *)
//! copula     = "equals" | "is"
//!
//! expr       = term { ("plus" | "+" | "minus" | "-") term }
//! term       = factor { ("times" | "*" | "divided" "by" | "/") factor }
//! factor     = number          (* 42, 2.5, 1e-10, as in a formula *)
//!            | agg-call
//!            | measure-ref
//!            | "(" expr ")"
//!
//! agg-call   = ("the")? ("sum"|"average"|"min"|"max") "of" measure-ref
//! measure-ref= measure-name { dim-phrase }
//! dim-phrase = "over" cat-list          (* aggregate over: DimensionSpec.over *)
//!            | ("by" | "for" "each") cat-list  (* keep/group:  DimensionSpec.by  *)
//! cat-list   = category-name { "and" category-name }
//! ```
//!
//! ## Function-id mapping (built-in registry)
//!
//! | phrase       | FuncId |
//! |--------------|--------|
//! | `sum of`     | `1`    |
//! | `average of` | `2`    |
//! | `min of`     | `3`    |
//! | `max of`     | `4`    |
//!
//! ## Design choices
//!
//! * The subject + copula (`Revenue equals`, `Revenue is`) is parsed and
//!   discarded: the returned [`Formula`] is only the right-hand-side [`Expr`].
//!   The target measure is a property of *where* the formula is stored, not of
//!   the expression tree.
//! * A dimension phrase binds to the nearest preceding measure reference,
//!   populating that `Ref`'s [`DimensionSpec`] (`over` -> aggregate over,
//!   `by`/`for each` -> keep). `except` is not surfaced by the grammar.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
// The attribute is only used inside #[cfg(test)] modules, so non-test
// coverage builds would otherwise warn that the feature is unused.
#![cfg_attr(coverage_nightly, allow(unused_features))]

use improv_core_model::{
    BinaryOp, CategoryId, DimensionSpec, Expr, Formula, FuncId, MeasureId, Model, UnaryOp, Value,
};
use thiserror::Error;

pub const FUNC_SUM: FuncId = FuncId(1);
pub const FUNC_AVERAGE: FuncId = FuncId(2);
pub const FUNC_MIN: FuncId = FuncId(3);
pub const FUNC_MAX: FuncId = FuncId(4);

/// Name-resolution context: measures and categories looked up by name.
pub struct NlContext<'m> {
    model: &'m Model,
}

impl<'m> NlContext<'m> {
    pub fn new(model: &'m Model) -> Self {
        NlContext { model }
    }

    // Names arrive lowercased from the tokenizer, so match case-insensitively,
    // and refuse a word that two names match.
    fn measure_id(&self, name: &str) -> Result<MeasureId, NlError> {
        let all = self.model.measures.values();
        let mut found = all.filter(|m| m.name.0.eq_ignore_ascii_case(name));
        match (found.next(), found.next()) {
            (Some(m), None) => Ok(m.id),
            (None, _) => Err(NlError::UnknownMeasure(name.into())),
            _ => Err(NlError::Ambiguous(name.into())),
        }
    }

    fn category_id(&self, name: &str) -> Result<CategoryId, NlError> {
        let all = self.model.categories.values();
        let mut found = all.filter(|c| c.name.0.eq_ignore_ascii_case(name));
        match (found.next(), found.next()) {
            (Some(c), None) => Ok(c.id),
            (None, _) => Err(NlError::UnknownCategory(name.into())),
            _ => Err(NlError::Ambiguous(name.into())),
        }
    }

    fn measure_name(&self, id: MeasureId) -> Option<&str> {
        self.model.measures.get(&id).map(|m| m.name.0.as_str())
    }

    fn category_name(&self, id: CategoryId) -> Option<&str> {
        self.model.categories.get(&id).map(|c| c.name.0.as_str())
    }
}

#[derive(Debug, Error, PartialEq)]
pub enum NlError {
    #[error("unknown measure: {0}")]
    UnknownMeasure(String),
    #[error("unknown category: {0}")]
    UnknownCategory(String),
    #[error("{0} is two names that differ in case only; write a formula with the exact name")]
    Ambiguous(String),
    #[error("unexpected end of input")]
    UnexpectedEof,
    #[error("unexpected token: {0}")]
    Unexpected(String),
    #[error("empty input")]
    Empty,
    #[error("formula nested too deeply (limit {MAX_PARSE_DEPTH})")]
    TooDeep,
    /// Past the formula limits every entry point shares
    /// ([`improv_core_model::MAX_FORMULA_DEPTH`] and `MAX_FORMULA_NODES`).
    #[error("{0}")]
    Limit(String),
}

/// Bound on parser recursion (paren nesting) plus binary-operator nodes, so
/// both the parser and anything that later walks the AST recursively
/// (describe, serialize, drop) stay far from the stack limit on hostile input.
/// Above `improv_core_model::MAX_FORMULA_DEPTH` (256), which then refuses a
/// tree too deep, so redundant parentheses still parse.
pub const MAX_PARSE_DEPTH: usize = improv_core_model::MAX_FORMULA_DEPTH + 64;

// ---------------------------------------------------------------------------
// Tokenizer
// ---------------------------------------------------------------------------

/// A token is just a lowercased word, or a symbol. Multi-word operators
/// ("divided by", "for each", "the sum of") are recognized by the parser from
/// this flat stream, so the tokenizer stays trivial.
///
/// Punctuation is dropped only where it is a sentence's: a `.` that ends the
/// text, and a `,` after a word and before another. Anywhere else it may be
/// part of a number, and dropping it would change the value: front ends try
/// this grammar on what the formula language refused, `Price * .5` included.
fn tokenize(text: &str) -> Result<Vec<String>, NlError> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut chars = text.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        // A number keeps its point and its exponent's sign: `2.5`, `1e-10`.
        let next_digit = chars.peek().is_some_and(|(_, c)| c.is_ascii_digit());
        if next_digit && word.starts_with(|c: char| c.is_ascii_digit()) {
            let point = ch == '.' && !word.contains(['.', 'e']);
            let sign = matches!(ch, '+' | '-') && word.ends_with('e');
            if point || sign {
                word.push(ch);
                continue;
            }
        }
        match ch {
            '+' | '-' | '*' | '/' | '(' | ')' => {
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
                out.push(ch.to_string());
            }
            '.' | ',' => {
                let rest = &text[i + 1..];
                let next = rest.trim_start();
                let dropped = if ch == '.' {
                    next.is_empty()
                } else {
                    next.len() < rest.len() && next.starts_with(char::is_alphabetic)
                };
                if !dropped {
                    let token = text[i..].split_whitespace().next().unwrap_or_default();
                    return Err(NlError::Unexpected(token.to_string()));
                }
            }
            c if c.is_whitespace() => {
                if !word.is_empty() {
                    out.push(std::mem::take(&mut word));
                }
            }
            c => word.push(c.to_ascii_lowercase()),
        }
    }
    if !word.is_empty() {
        out.push(word);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Parser (recursive descent over the token stream)
// ---------------------------------------------------------------------------

struct Parser<'a, 'm> {
    toks: &'a [String],
    pos: usize,
    ctx: &'a NlContext<'m>,
    /// Open parens on the current path plus every binary-op node built so far:
    /// an upper bound on both recursion depth and AST depth.
    depth: usize,
}

/// Reserved words that can never be a measure/category name.
fn is_keyword(w: &str) -> bool {
    matches!(
        w,
        "plus"
            | "minus"
            | "times"
            | "divided"
            | "by"
            | "over"
            | "for"
            | "each"
            | "and"
            | "of"
            | "the"
            | "sum"
            | "average"
            | "min"
            | "max"
            | "equals"
            | "is"
    )
}

impl<'a, 'm> Parser<'a, 'm> {
    fn peek(&self) -> Option<&str> {
        self.toks.get(self.pos).map(String::as_str)
    }

    fn peek2(&self) -> Option<&str> {
        self.toks.get(self.pos + 1).map(String::as_str)
    }

    fn bump(&mut self) -> Option<&str> {
        let t = self.toks.get(self.pos).map(String::as_str);
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn eat(&mut self, w: &str) -> bool {
        if self.peek() == Some(w) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    /// sentence = [ subject copula ] expr
    /// Charge one unit of depth; error once over [`MAX_PARSE_DEPTH`].
    fn deeper(&mut self) -> Result<(), NlError> {
        self.depth += 1;
        if self.depth > MAX_PARSE_DEPTH {
            return Err(NlError::TooDeep);
        }
        Ok(())
    }

    fn parse_sentence(&mut self) -> Result<Expr, NlError> {
        if self.toks.is_empty() {
            return Err(NlError::Empty);
        }
        // Optional "<subject> equals|is". Only strip when a copula actually
        // follows the first word, so "price times quantity" (no copula) parses
        // as a bare expression.
        if self.peek2() == Some("equals") || self.peek2() == Some("is") {
            self.bump(); // subject
            self.bump(); // copula
        }
        let e = self.parse_expr()?;
        match self.peek() {
            None => Ok(e),
            Some(t) => Err(NlError::Unexpected(t.to_string())),
        }
    }

    /// expr = term { (plus|+|minus|-) term }
    fn parse_expr(&mut self) -> Result<Expr, NlError> {
        let mut lhs = self.parse_term()?;
        loop {
            let op = match self.peek() {
                Some("plus") | Some("+") => BinaryOp::Add,
                Some("minus") | Some("-") => BinaryOp::Sub,
                _ => break,
            };
            self.bump();
            self.deeper()?;
            let rhs = self.parse_term()?;
            lhs = Expr::BinaryOp(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    /// term = factor { (times|*|divided by|/) factor }
    fn parse_term(&mut self) -> Result<Expr, NlError> {
        let mut lhs = self.parse_factor()?;
        loop {
            let op = match self.peek() {
                Some("times") | Some("*") => BinaryOp::Mul,
                Some("/") => BinaryOp::Div,
                Some("divided") if self.peek2() == Some("by") => {
                    self.bump(); // "divided"
                    BinaryOp::Div // "by" consumed below
                }
                _ => break,
            };
            self.bump(); // operator token ("times"/"*"/"/"/"by")
            self.deeper()?;
            let rhs = self.parse_factor()?;
            lhs = Expr::BinaryOp(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    /// factor = number | agg-call | measure-ref | "(" expr ")"
    fn parse_factor(&mut self) -> Result<Expr, NlError> {
        match self.peek() {
            None => Err(NlError::UnexpectedEof),
            Some("(") => {
                self.bump();
                self.deeper()?;
                let e = improv_core_model::grow_stack(|| self.parse_expr())?;
                self.depth -= 1; // parens add recursion, not AST depth
                if !self.eat(")") {
                    return Err(NlError::Unexpected(
                        self.peek().unwrap_or("<eof>").to_string(),
                    ));
                }
                Ok(e)
            }
            // "the sum of ...", "sum of ...", etc.
            Some("the") if self.peek2().is_some_and(is_agg_word) => {
                self.bump(); // "the"
                self.parse_agg()
            }
            Some(w) if is_agg_word(w) => self.parse_agg(),
            Some(w) => {
                // Only a word that starts with a digit is a number, so a
                // measure named `inf` or `nan` stays a name.
                let digit = w.starts_with(|c: char| c.is_ascii_digit());
                if let Some(n) = w.parse::<f64>().ok().filter(|_| digit) {
                    // `1e999` is an error, as in the formula language.
                    if n.is_infinite() {
                        return Err(NlError::Unexpected(w.to_string()));
                    }
                    self.bump();
                    return Ok(Expr::Literal(Value::Number(n)));
                }
                self.parse_measure_ref()
            }
        }
    }

    /// agg-call = ("sum"|"average"|"min"|"max") "of" measure-ref
    fn parse_agg(&mut self) -> Result<Expr, NlError> {
        let func = match self.bump() {
            Some("sum") => FUNC_SUM,
            Some("average") => FUNC_AVERAGE,
            Some("min") => FUNC_MIN,
            Some("max") => FUNC_MAX,
            other => return Err(NlError::Unexpected(other.unwrap_or("<eof>").to_string())),
        };
        if !self.eat("of") {
            return Err(NlError::Unexpected(
                self.peek().unwrap_or("<eof>").to_string(),
            ));
        }
        let arg = self.parse_measure_ref()?;
        Ok(Expr::Call(func, vec![arg]))
    }

    /// measure-ref = measure-name { dim-phrase }
    fn parse_measure_ref(&mut self) -> Result<Expr, NlError> {
        let name = match self.peek() {
            None => return Err(NlError::UnexpectedEof),
            Some(w) if is_keyword(w) => return Err(NlError::Unexpected(w.to_string())),
            Some(w) => w.to_string(),
        };
        let id = self.ctx.measure_id(&name)?;
        self.bump();

        let mut spec = DimensionSpec::default();
        loop {
            match self.peek() {
                Some("over") => {
                    self.bump();
                    spec.over.extend(self.parse_cat_list()?);
                }
                Some("by") => {
                    self.bump();
                    spec.by.extend(self.parse_cat_list()?);
                }
                Some("for") if self.peek2() == Some("each") => {
                    self.bump(); // "for"
                    self.bump(); // "each"
                    spec.by.extend(self.parse_cat_list()?);
                }
                _ => break,
            }
        }
        Ok(Expr::Ref(id, spec))
    }

    /// cat-list = category-name { "and" category-name }
    fn parse_cat_list(&mut self) -> Result<Vec<CategoryId>, NlError> {
        let mut cats = vec![self.parse_cat()?];
        while self.eat("and") {
            cats.push(self.parse_cat()?);
        }
        Ok(cats)
    }

    fn parse_cat(&mut self) -> Result<CategoryId, NlError> {
        let name = match self.peek() {
            None => return Err(NlError::UnexpectedEof),
            Some(w) if is_keyword(w) => return Err(NlError::Unexpected(w.to_string())),
            Some(w) => w.to_string(),
        };
        let id = self.ctx.category_id(&name)?;
        self.bump();
        Ok(id)
    }
}

fn is_agg_word(w: &str) -> bool {
    matches!(w, "sum" | "average" | "min" | "max")
}

/// Parse a controlled sentence into a [`Formula`] (its right-hand-side Expr).
pub fn parse_nl_formula(ctx: &NlContext, text: &str) -> Result<Formula, NlError> {
    let toks = tokenize(text)?;
    let mut p = Parser {
        toks: &toks,
        pos: 0,
        ctx,
        depth: 0,
    };
    let expr = p.parse_sentence()?;
    expr.check_limits().map_err(NlError::Limit)?;
    Ok(Formula::new(expr))
}

// ---------------------------------------------------------------------------
// Describe (Expr -> English)
// ---------------------------------------------------------------------------

/// Render a [`Formula`] back into a controlled English sentence.
pub fn describe_formula(ctx: &NlContext, formula: &Formula) -> String {
    describe_expr(ctx, &formula.expr)
}

fn describe_expr(ctx: &NlContext, e: &Expr) -> String {
    improv_core_model::grow_stack(|| describe_here(ctx, e))
}

fn describe_here(ctx: &NlContext, e: &Expr) -> String {
    match e {
        Expr::Literal(Value::Number(n)) => fmt_num(*n),
        Expr::Literal(v) => format!("{v:?}"),
        Expr::Ref(id, spec) => describe_ref(ctx, *id, spec),
        Expr::UnaryOp(op, inner) => {
            let word = match op {
                UnaryOp::Neg => "negative",
                UnaryOp::Not => "not",
            };
            format!("{word} {}", describe_operand(ctx, inner, u8::MAX))
        }
        Expr::BinaryOp(op, l, r) => {
            let word = match op {
                BinaryOp::Add => "plus",
                BinaryOp::Sub => "minus",
                BinaryOp::Mul => "times",
                BinaryOp::Div => "divided by",
                // Comparison/logical ops are outside the CNL surface; render a
                // best-effort symbol so describe never panics.
                BinaryOp::And => "and",
                BinaryOp::Or => "or",
                BinaryOp::Eq => "equals",
                BinaryOp::Ne => "does not equal",
                BinaryOp::Lt => "is less than",
                BinaryOp::Le => "is at most",
                BinaryOp::Gt => "is greater than",
                BinaryOp::Ge => "is at least",
                BinaryOp::Pow => "to the power of",
                BinaryOp::Concat => "joined with",
            };
            // The parser joins operators of one level from the left, so a
            // right operand of the same level needs its parentheses. A
            // comparison or a power reads clearly only with them on both.
            let p = level(op);
            let alone = matches!(p, 3 | 7);
            let l = describe_operand(ctx, l, if alone { p + 1 } else { p });
            let r = describe_operand(ctx, r, p + 1);
            format!("{l} {word} {r}")
        }
        Expr::Call(func, args) => {
            // The CNL's own words cover one-argument SUM/AVERAGE/MIN/MAX; a
            // WHERE or window, or any other function, is described as itself.
            let markers = args.iter().any(|a| {
                matches!(a, Expr::Call(id, _) if *id == improv_core_model::functions::WHERE
                    || *id == improv_core_model::functions::WINDOW
                    || *id == improv_core_model::functions::INTO)
            });
            // A named LAMBDA is called by its name.
            if let Some(l) = improv_core_model::functions::named_lambda_of(*func)
                .and_then(|id| ctx.model.lambdas.get(&id))
            {
                let rendered: Vec<String> = args.iter().map(|a| describe_expr(ctx, a)).collect();
                return format!("{}({})", l.name.0, rendered.join(", "));
            }
            let name = match *func {
                _ if markers || args.len() != 1 => {
                    let rendered: Vec<String> =
                        args.iter().map(|a| describe_expr(ctx, a)).collect();
                    let name = improv_core_model::functions::by_id(*func)
                        .map_or_else(|| format!("function {}", func.0), |d| d.name.to_string());
                    return format!("{name}({})", rendered.join(", "));
                }
                FUNC_SUM => "sum",
                FUNC_AVERAGE => "average",
                FUNC_MIN => "min",
                FUNC_MAX => "max",
                other => {
                    let name = improv_core_model::functions::by_id(other)
                        .map_or_else(|| format!("function {}", other.0), |d| d.name.to_string());
                    let rendered: Vec<String> =
                        args.iter().map(|a| describe_expr(ctx, a)).collect();
                    return format!("{name}({})", rendered.join(", "));
                }
            };
            format!("the {name} of {}", join_args(ctx, args))
        }
        Expr::Category(c) => ctx
            .category_name(*c)
            .map_or_else(|| format!("category {}", c.0), str::to_string),
    }
}

/// How tightly an operator binds (higher is tighter).
fn level(op: &BinaryOp) -> u8 {
    match op {
        BinaryOp::Or => 1,
        BinaryOp::And => 2,
        BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
            3
        }
        BinaryOp::Concat => 4,
        BinaryOp::Add | BinaryOp::Sub => 5,
        BinaryOp::Mul | BinaryOp::Div => 6,
        BinaryOp::Pow => 7,
    }
}

/// An operand, in parentheses if it is an operation looser than `min`.
fn describe_operand(ctx: &NlContext, e: &Expr, min: u8) -> String {
    let s = describe_expr(ctx, e);
    match e {
        Expr::BinaryOp(op, ..) if level(op) < min => format!("({s})"),
        _ => s,
    }
}

fn join_args(ctx: &NlContext, args: &[Expr]) -> String {
    args.iter()
        .map(|a| describe_expr(ctx, a))
        .collect::<Vec<_>>()
        .join(" and ")
}

fn describe_ref(ctx: &NlContext, id: MeasureId, spec: &DimensionSpec) -> String {
    let mut s = ctx
        .measure_name(id)
        .map(str::to_string)
        .unwrap_or_else(|| format!("measure {}", id.0));
    if !spec.over.is_empty() {
        s.push_str(" over ");
        s.push_str(&cat_list(ctx, &spec.over));
    }
    if !spec.by.is_empty() {
        s.push_str(" for each ");
        s.push_str(&cat_list(ctx, &spec.by));
    }
    s
}

fn cat_list(ctx: &NlContext, cats: &[CategoryId]) -> String {
    cats.iter()
        .map(|c| {
            ctx.category_name(*c)
                .map(str::to_string)
                .unwrap_or_else(|| format!("category {}", c.0))
        })
        .collect::<Vec<_>>()
        .join(" and ")
}

/// The formula language's spelling of `n` (`2.5`, `1e-10`), which the
/// tokenizer above reads back as one word.
fn fmt_num(n: f64) -> String {
    match improv_core_model::parser::number_literal(n.abs()) {
        Some(s) if n < 0.0 => format!("-{s}"),
        Some(s) => s,
        None => format!("{n}"), // inf, NaN: no literal
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use improv_core_model::{CategoryId, Measure, MeasureId, MeasureKind, Model, Name, ValueType};

    const TIME: CategoryId = CategoryId(1);
    const PRODUCT: CategoryId = CategoryId(2);
    const PRICE: MeasureId = MeasureId(100);
    const QUANTITY: MeasureId = MeasureId(101);
    const REVENUE: MeasureId = MeasureId(102);

    fn fixture() -> Model {
        let mut m = Model::new();
        m.add_category(TIME, "Time");
        m.add_category(PRODUCT, "Product");
        for (id, name, cats) in [
            (PRICE, "Price", vec![PRODUCT]),
            (QUANTITY, "Quantity", vec![TIME, PRODUCT]),
            (REVENUE, "Revenue", vec![TIME, PRODUCT]),
        ] {
            m.add_measure(Measure {
                id,
                name: Name(name.into()),
                value_type: ValueType::Number,
                categories: cats,
                kind: MeasureKind::Input,
                description: None,
                format: None,
            });
        }
        m
    }

    fn refr(id: MeasureId) -> Expr {
        Expr::Ref(id, DimensionSpec::default())
    }

    #[test]
    fn parses_multiplication() {
        let m = fixture();
        let ctx = NlContext::new(&m);
        let f = parse_nl_formula(&ctx, "price times quantity").unwrap();
        assert_eq!(
            f.expr,
            Expr::BinaryOp(
                BinaryOp::Mul,
                Box::new(refr(PRICE)),
                Box::new(refr(QUANTITY))
            )
        );
    }

    /// English has no case, so of `Price` and `price` it cannot mean one.
    #[test]
    fn refuses_a_word_two_names_match() {
        let mut m = fixture();
        let mut twin = m.measures[&PRICE].clone();
        twin.id = MeasureId(900);
        twin.name = Name("PRICE".into());
        m.add_measure(twin);
        m.add_category(CategoryId(90), "TIME");
        for (text, word) in [
            ("price times quantity", "price"),
            ("the sum of quantity over time", "time"),
        ] {
            let e = parse_nl_formula(&NlContext::new(&m), text).unwrap_err();
            assert_eq!(e, NlError::Ambiguous(word.into()));
        }
    }

    #[test]
    fn strips_subject_and_copula() {
        let m = fixture();
        let ctx = NlContext::new(&m);
        let a = parse_nl_formula(&ctx, "Revenue equals price times quantity.").unwrap();
        let b = parse_nl_formula(&ctx, "price times quantity").unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn parses_sum_aggregation() {
        let m = fixture();
        let ctx = NlContext::new(&m);
        let f = parse_nl_formula(&ctx, "the sum of revenue over time for each product").unwrap();
        let expected = Expr::Call(
            FUNC_SUM,
            vec![Expr::Ref(
                REVENUE,
                DimensionSpec {
                    over: vec![TIME],
                    by: vec![PRODUCT],
                    except: vec![],
                },
            )],
        );
        assert_eq!(f.expr, expected);
    }

    #[test]
    fn arithmetic_precedence() {
        // price times quantity plus revenue  ==  (price*quantity) + revenue
        let m = fixture();
        let ctx = NlContext::new(&m);
        let f = parse_nl_formula(&ctx, "price times quantity plus revenue").unwrap();
        let expected = Expr::BinaryOp(
            BinaryOp::Add,
            Box::new(Expr::BinaryOp(
                BinaryOp::Mul,
                Box::new(refr(PRICE)),
                Box::new(refr(QUANTITY)),
            )),
            Box::new(refr(REVENUE)),
        );
        assert_eq!(f.expr, expected);
    }

    #[test]
    fn divided_by_multiword() {
        let m = fixture();
        let ctx = NlContext::new(&m);
        let f = parse_nl_formula(&ctx, "revenue divided by quantity").unwrap();
        assert_eq!(
            f.expr,
            Expr::BinaryOp(
                BinaryOp::Div,
                Box::new(refr(REVENUE)),
                Box::new(refr(QUANTITY))
            )
        );
    }

    #[test]
    fn describes_expr() {
        let m = fixture();
        let ctx = NlContext::new(&m);
        let e = Expr::Call(
            FUNC_SUM,
            vec![Expr::Ref(
                REVENUE,
                DimensionSpec {
                    over: vec![TIME],
                    by: vec![PRODUCT],
                    except: vec![],
                },
            )],
        );
        let s = describe_formula(&ctx, &Formula::new(e));
        assert_eq!(s, "the sum of Revenue over Time for each Product");
    }

    #[test]
    fn describes_multiplication() {
        let m = fixture();
        let ctx = NlContext::new(&m);
        let e = Expr::BinaryOp(
            BinaryOp::Mul,
            Box::new(refr(PRICE)),
            Box::new(refr(QUANTITY)),
        );
        assert_eq!(
            describe_formula(&ctx, &Formula::new(e)),
            "Price times Quantity"
        );
    }

    #[test]
    fn round_trip_stable() {
        let m = fixture();
        let ctx = NlContext::new(&m);
        let originals = [
            Expr::BinaryOp(
                BinaryOp::Mul,
                Box::new(refr(PRICE)),
                Box::new(refr(QUANTITY)),
            ),
            Expr::Call(
                FUNC_SUM,
                vec![Expr::Ref(
                    REVENUE,
                    DimensionSpec {
                        over: vec![TIME],
                        by: vec![PRODUCT],
                        except: vec![],
                    },
                )],
            ),
            Expr::BinaryOp(
                BinaryOp::Add,
                Box::new(Expr::BinaryOp(
                    BinaryOp::Mul,
                    Box::new(refr(PRICE)),
                    Box::new(refr(QUANTITY)),
                )),
                Box::new(refr(REVENUE)),
            ),
        ];
        for orig in originals {
            let f = Formula::new(orig.clone());
            let text = describe_formula(&ctx, &f);
            let reparsed = parse_nl_formula(&ctx, &text)
                .unwrap_or_else(|e| panic!("reparse of {text:?} failed: {e}"));
            assert_eq!(reparsed.expr, orig, "round trip via {text:?}");
        }
    }

    #[test]
    fn unknown_measure_errors() {
        let m = fixture();
        let ctx = NlContext::new(&m);
        let err = parse_nl_formula(&ctx, "widgets times quantity").unwrap_err();
        assert_eq!(err, NlError::UnknownMeasure("widgets".into()));
    }

    #[test]
    fn unknown_category_errors() {
        let m = fixture();
        let ctx = NlContext::new(&m);
        let err = parse_nl_formula(&ctx, "the sum of revenue over region").unwrap_err();
        assert_eq!(err, NlError::UnknownCategory("region".into()));
    }

    /// Run `f` on a 1 MiB thread (a Windows main thread; tokio workers get
    /// 2 MiB), so an unbounded recursion would abort the test process.
    fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(f)
            .unwrap()
            .join()
            .unwrap()
    }

    #[test]
    fn deep_parens_error_without_overflow() {
        // The S3 repro: ~200 KB of nested parens used to overflow the stack.
        let err = on_small_stack(|| {
            let m = fixture();
            let text = format!("{}1{}", "(".repeat(100_000), ")".repeat(100_000));
            parse_nl_formula(&NlContext::new(&m), &text).unwrap_err()
        });
        assert_eq!(err, NlError::TooDeep);
    }

    #[test]
    fn long_operator_chain_errors_without_overflow() {
        // A flat chain builds a left-deep AST; bounding it keeps describe and
        // drop (both recursive) safe too.
        let err = on_small_stack(|| {
            let m = fixture();
            let text = vec!["1"; 100_000].join(" plus ");
            parse_nl_formula(&NlContext::new(&m), &text).unwrap_err()
        });
        assert_eq!(err, NlError::TooDeep);
    }

    #[test]
    fn moderate_nesting_still_parses() {
        let (text, chain, f) = on_small_stack(|| {
            let m = fixture();
            let ctx = NlContext::new(&m);
            let n = MAX_PARSE_DEPTH - 1;
            let text = format!("{}price{}", "(".repeat(n), ")".repeat(n));
            let text = parse_nl_formula(&ctx, &text).map(|f| f.expr);
            let chain = vec!["price"; improv_core_model::MAX_FORMULA_DEPTH].join(" plus ");
            let f = parse_nl_formula(&ctx, &chain).unwrap();
            // The deepest allowed formula describes back to itself.
            let back = parse_nl_formula(&ctx, &describe_formula(&ctx, &f)).unwrap();
            (text, back == f, f)
        });
        assert_eq!(text, Ok(refr(PRICE)));
        assert!(chain);
        assert_eq!(
            f.expr.depth_and_nodes().0,
            improv_core_model::MAX_FORMULA_DEPTH
        );
    }

    #[test]
    fn a_tree_past_the_formula_depth_limit_is_refused() {
        // Under the CNL's own node cap, but deeper than a store can read back.
        let m = fixture();
        let ctx = NlContext::new(&m);
        let chain = vec!["price"; improv_core_model::MAX_FORMULA_DEPTH + 1].join(" plus ");
        let want = format!(
            "formula nests too deeply ({} levels; the limit is {})",
            improv_core_model::MAX_FORMULA_DEPTH + 1,
            improv_core_model::MAX_FORMULA_DEPTH
        );
        assert_eq!(parse_nl_formula(&ctx, &chain), Err(NlError::Limit(want)));
    }
}
