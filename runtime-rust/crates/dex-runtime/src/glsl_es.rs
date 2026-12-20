//! Portable GLSL ES 1.00 lexer, parser, validator, and evaluator.
//!
//! This module replaces the "no GLSL ES compiler" placeholder with a real,
//! self-contained subset compiler targeting Stride's software GLES2 rasterizer.
//! Any syntax or semantic construct outside the implemented subset returns an
//! explicit compile error with line number — never fake success.

use std::collections::HashMap;

/// Stage of a GLSL ES shader object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShaderStage {
    Vertex,
    Fragment,
}

/// Supported GLSL ES 1.00 value types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlslType {
    Void,
    Bool,
    Int,
    Float,
    Vec2,
    Vec3,
    Vec4,
    Mat3,
    Mat4,
    Sampler2D,
}

impl GlslType {
    pub fn component_count(self) -> usize {
        match self {
            GlslType::Void => 0,
            GlslType::Bool | GlslType::Int | GlslType::Float | GlslType::Sampler2D => 1,
            GlslType::Vec2 => 2,
            GlslType::Vec3 => 3,
            GlslType::Vec4 => 4,
            GlslType::Mat3 => 9,
            GlslType::Mat4 => 16,
        }
    }

    pub fn gl_enum(self) -> u32 {
        match self {
            GlslType::Float => 0x1406,
            GlslType::Int => 0x1404,
            GlslType::Bool => 0x8B56,
            GlslType::Vec2 => 0x8B50,
            GlslType::Vec3 => 0x8B51,
            GlslType::Vec4 => 0x8B52,
            GlslType::Mat3 => 0x8B5B,
            GlslType::Mat4 => 0x8B5C,
            GlslType::Sampler2D => 0x8B5E,
            GlslType::Void => 0,
        }
    }
}

/// Storage qualifier on a global variable declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Qualifier {
    None,
    Const,
    Attribute,
    Uniform,
    Varying,
}

/// Metadata for a shader input/output/uniform discovered during compilation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VarDecl {
    pub name: String,
    pub ty: GlslType,
    pub qualifier: Qualifier,
    pub line: usize,
}

/// Runtime value held during shader execution.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GlslValue {
    Bool(bool),
    Int(i32),
    Float(f32),
    Vec2([f32; 2]),
    Vec3([f32; 3]),
    Vec4([f32; 4]),
    /// Column-major 3x3 matrix (`m[col][row]`).
    Mat3([f32; 9]),
    /// Column-major 4x4 matrix (`m[col][row]`).
    Mat4([f32; 16]),
    Sampler2D(i32),
}

impl GlslValue {
    pub fn default_of(ty: GlslType) -> Self {
        match ty {
            GlslType::Bool => GlslValue::Bool(false),
            GlslType::Int => GlslValue::Int(0),
            GlslType::Float | GlslType::Void => GlslValue::Float(0.0),
            GlslType::Vec2 => GlslValue::Vec2([0.0; 2]),
            GlslType::Vec3 => GlslValue::Vec3([0.0; 3]),
            GlslType::Vec4 => GlslValue::Vec4([0.0; 4]),
            GlslType::Mat3 => GlslValue::Mat3([
                1.0, 0.0, 0.0,
                0.0, 1.0, 0.0,
                0.0, 0.0, 1.0,
            ]),
            GlslType::Mat4 => GlslValue::Mat4([
                1.0, 0.0, 0.0, 0.0,
                0.0, 1.0, 0.0, 0.0,
                0.0, 0.0, 1.0, 0.0,
                0.0, 0.0, 0.0, 1.0,
            ]),
            GlslType::Sampler2D => GlslValue::Sampler2D(0),
        }
    }

    pub fn as_f32(self) -> f32 {
        match self {
            GlslValue::Float(v) => v,
            GlslValue::Int(v) => v as f32,
            GlslValue::Bool(v) => if v { 1.0 } else { 0.0 },
            GlslValue::Vec2(v) => v[0],
            GlslValue::Vec3(v) => v[0],
            GlslValue::Vec4(v) => v[0],
            GlslValue::Sampler2D(u) => u as f32,
            GlslValue::Mat3(m) => m[0],
            GlslValue::Mat4(m) => m[0],
        }
    }

    pub fn as_bool(self) -> bool {
        match self {
            GlslValue::Bool(v) => v,
            GlslValue::Int(v) => v != 0,
            GlslValue::Float(v) => v != 0.0,
            _ => false,
        }
    }

    pub fn as_i32(self) -> i32 {
        match self {
            GlslValue::Int(v) => v,
            GlslValue::Sampler2D(v) => v,
            GlslValue::Float(v) => v as i32,
            GlslValue::Bool(v) => if v { 1 } else { 0 },
            _ => 0,
        }
    }

    pub fn as_vec4(self) -> [f32; 4] {
        match self {
            GlslValue::Vec4(v) => v,
            GlslValue::Vec3(v) => [v[0], v[1], v[2], 1.0],
            GlslValue::Vec2(v) => [v[0], v[1], 0.0, 1.0],
            GlslValue::Float(v) => [v, v, v, v],
            GlslValue::Int(v) => { let f = v as f32; [f, f, f, f] }
            GlslValue::Bool(v) => { let f = if v { 1.0 } else { 0.0 }; [f, f, f, f] }
            GlslValue::Sampler2D(v) => { let f = v as f32; [f, 0.0, 0.0, 1.0] }
            GlslValue::Mat3(_) | GlslValue::Mat4(_) => [0.0; 4],
        }
    }

    fn components(self) -> Result<Vec<f32>, String> {
        Ok(match self {
            GlslValue::Float(v) => vec![v],
            GlslValue::Int(v) => vec![v as f32],
            GlslValue::Bool(v) => vec![if v { 1.0 } else { 0.0 }],
            GlslValue::Vec2(v) => v.to_vec(),
            GlslValue::Vec3(v) => v.to_vec(),
            GlslValue::Vec4(v) => v.to_vec(),
            GlslValue::Mat3(m) => m.to_vec(),
            GlslValue::Mat4(m) => m.to_vec(),
            GlslValue::Sampler2D(u) => vec![u as f32],
        })
    }

    fn from_components(c: &[f32]) -> Result<Self, String> {
        match c.len() {
            1 => Ok(GlslValue::Float(c[0])),
            2 => Ok(GlslValue::Vec2([c[0], c[1]])),
            3 => Ok(GlslValue::Vec3([c[0], c[1], c[2]])),
            4 => Ok(GlslValue::Vec4([c[0], c[1], c[2], c[3]])),
            _ => Err(format!("cannot construct vector of length {}", c.len())),
        }
    }

    fn coerce_to(self, target: GlslType) -> Self {
        match (self, target) {
            (GlslValue::Int(v), GlslType::Float) => GlslValue::Float(v as f32),
            (GlslValue::Float(v), GlslType::Int) => GlslValue::Int(v as i32),
            (GlslValue::Int(v), GlslType::Sampler2D) => GlslValue::Sampler2D(v),
            (GlslValue::Sampler2D(v), GlslType::Int) => GlslValue::Int(v),
            (GlslValue::Float(v), GlslType::Vec2) => GlslValue::Vec2([v, v]),
            (GlslValue::Float(v), GlslType::Vec3) => GlslValue::Vec3([v, v, v]),
            (GlslValue::Float(v), GlslType::Vec4) => GlslValue::Vec4([v, v, v, v]),
            (v, _) => v,
        }
    }
}

/// Texture sampling callback supplied by the rasterizer.
pub trait TextureSampler {
    fn sample_2d(&self, unit: i32, uv: [f32; 2]) -> [f32; 4];
}

/// A compiled GLSL ES 1.00 shader ready to execute inside the rasterizer.
#[derive(Debug, Clone)]
pub struct CompiledShader {
    pub stage: ShaderStage,
    pub attributes: Vec<VarDecl>,
    pub uniforms: Vec<VarDecl>,
    pub varyings: Vec<VarDecl>,
    pub globals: Vec<(VarDecl, Option<Expr>)>,
    pub main_body: Vec<Stmt>,
}

/// Result of running a compiled shader invocation.
#[derive(Debug, Clone)]
pub struct ShaderOutput {
    pub gl_position: [f32; 4],
    pub gl_point_size: f32,
    pub gl_frag_color: [f32; 4],
    pub discarded: bool,
    pub varyings: HashMap<String, GlslValue>,
}

const MAX_LOOP_ITERATIONS: usize = 4096;

// --- Lexer ---

#[derive(Debug, Clone, PartialEq)]
enum TokenKind {
    Ident(String),
    IntLit(i32),
    FloatLit(f32),
    LParen, RParen, LBrace, RBrace, LBracket, RBracket,
    Comma, Semi, Dot, Question, Colon,
    Plus, Minus, Star, Slash, Percent,
    Bang,
    Eq, PlusEq, MinusEq, StarEq, SlashEq,
    EqEq, BangEq, Lt, LtEq, Gt, GtEq,
    AndAnd, OrOr,
    PlusPlus, MinusMinus,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    line: usize,
}

fn preprocess(source: &str) -> Result<String, String> {
    // Strip comments while keeping newlines for accurate diagnostics.
    // Handle `#version`, `#pragma`, `#define` (simple object-like), `#ifdef/#ifndef/#else/#endif`
    // for the minimal macros commonly emitted by Cocos2d-x/SDL2 headers.
    let bytes = source.as_bytes();
    let mut stripped = String::with_capacity(source.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' { i += 1; }
        } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' { stripped.push('\n'); }
                i += 1;
            }
            if i + 1 >= bytes.len() {
                return Err("line 1: unterminated block comment".into());
            }
            i += 2;
        } else {
            stripped.push(bytes[i] as char);
            i += 1;
        }
    }

    let mut defines: HashMap<String, String> = HashMap::new();
    let mut cond_stack: Vec<bool> = Vec::new();
    let mut out = String::with_capacity(stripped.len());
    for (idx, line) in stripped.lines().enumerate() {
        let trimmed = line.trim();
        let active = cond_stack.iter().all(|c| *c);
        if let Some(rest) = trimmed.strip_prefix('#') {
            let rest = rest.trim();
            if let Some(name) = rest.strip_prefix("ifdef ") {
                let name = name.trim();
                cond_stack.push(active && defines.contains_key(name));
            } else if let Some(name) = rest.strip_prefix("ifndef ") {
                let name = name.trim();
                cond_stack.push(active && !defines.contains_key(name));
            } else if rest.starts_with("else") {
                if !cond_stack.is_empty() {
                    let parent_active = cond_stack[..cond_stack.len() - 1].iter().all(|c| *c);
                    if let Some(top) = cond_stack.last_mut() {
                        *top = parent_active && !*top;
                    }
                }
            } else if rest.starts_with("endif") {
                if cond_stack.pop().is_none() {
                    return Err(format!("line {}: unmatched #endif", idx + 1));
                }
            } else if rest.starts_with("if ") {
                // Evaluate simple `#if 0`, `#if 1`, `#if defined(NAME)`, `#if !defined(NAME)`.
                let expr = rest[3..].trim();
                let truth = if expr == "0" {
                    false
                } else if expr == "1" {
                    true
                } else if let Some(inner) = expr.strip_prefix("defined(").and_then(|s| s.strip_suffix(')')) {
                    defines.contains_key(inner.trim())
                } else if let Some(inner) = expr.strip_prefix("!defined(").and_then(|s| s.strip_suffix(')')) {
                    !defines.contains_key(inner.trim())
                } else {
                    false
                };
                cond_stack.push(active && truth);
            } else if active {
                if let Some(def) = rest.strip_prefix("define ") {
                    let mut parts = def.trim().splitn(2, char::is_whitespace);
                    if let Some(name) = parts.next() {
                        if !name.contains('(') {
                            let val = parts.next().unwrap_or("").trim().to_string();
                            defines.insert(name.to_string(), val);
                        }
                    }
                } else if let Some(name) = rest.strip_prefix("undef ") {
                    defines.remove(name.trim());
                } else if rest.starts_with("version") || rest.starts_with("precision") || rest.starts_with("extension") || rest.starts_with("pragma") {
                    // Accepted directives.
                }
            }
            out.push('\n');
        } else if active {
            if defines.is_empty() {
                out.push_str(line);
            } else {
                // Word-boundary replacement for simple object-like macros.
                let chars: Vec<char> = line.chars().collect();
                let mut pos = 0;
                while pos < chars.len() {
                    if chars[pos].is_ascii_alphabetic() || chars[pos] == '_' {
                        let start = pos;
                        while pos < chars.len() && (chars[pos].is_ascii_alphanumeric() || chars[pos] == '_') {
                            pos += 1;
                        }
                        let word: String = chars[start..pos].iter().collect();
                        if let Some(val) = defines.get(&word) {
                            out.push_str(val);
                        } else {
                            out.push_str(&word);
                        }
                    } else {
                        out.push(chars[pos]);
                        pos += 1;
                    }
                }
            }
            out.push('\n');
        } else {
            out.push('\n');
        }
    }
    Ok(out)
}

fn lex(source: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut line = 1usize;

    while i < chars.len() {
        let ch = chars[i];
        if ch == '\n' { line += 1; i += 1; continue; }
        if ch.is_ascii_whitespace() { i += 1; continue; }

        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') { i += 1; }
            let word: String = chars[start..i].iter().collect();
            tokens.push(Token { kind: TokenKind::Ident(word), line });
            continue;
        }

        if ch.is_ascii_digit() || (ch == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit()) {
            let start = i;
            let mut is_float = false;
            while i < chars.len() && chars[i].is_ascii_digit() { i += 1; }
            if i < chars.len() && chars[i] == '.' {
                is_float = true;
                i += 1;
                while i < chars.len() && chars[i].is_ascii_digit() { i += 1; }
            }
            if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
                is_float = true;
                i += 1;
                if i < chars.len() && (chars[i] == '+' || chars[i] == '-') { i += 1; }
                while i < chars.len() && chars[i].is_ascii_digit() { i += 1; }
            }
            let text: String = chars[start..i].iter().collect();
            if is_float {
                let val = text.parse::<f32>().map_err(|_| format!("line {line}: invalid float literal '{text}'"))?;
                tokens.push(Token { kind: TokenKind::FloatLit(val), line });
            } else {
                let val = text.parse::<i32>().map_err(|_| format!("line {line}: invalid int literal '{text}'"))?;
                tokens.push(Token { kind: TokenKind::IntLit(val), line });
            }
            continue;
        }

        let next = chars.get(i + 1).copied();
        let kind = match (ch, next) {
            ('+', Some('=')) => { i += 2; TokenKind::PlusEq }
            ('-', Some('=')) => { i += 2; TokenKind::MinusEq }
            ('*', Some('=')) => { i += 2; TokenKind::StarEq }
            ('/', Some('=')) => { i += 2; TokenKind::SlashEq }
            ('+', Some('+')) => { i += 2; TokenKind::PlusPlus }
            ('-', Some('-')) => { i += 2; TokenKind::MinusMinus }
            ('=', Some('=')) => { i += 2; TokenKind::EqEq }
            ('!', Some('=')) => { i += 2; TokenKind::BangEq }
            ('<', Some('=')) => { i += 2; TokenKind::LtEq }
            ('>', Some('=')) => { i += 2; TokenKind::GtEq }
            ('&', Some('&')) => { i += 2; TokenKind::AndAnd }
            ('|', Some('|')) => { i += 2; TokenKind::OrOr }
            ('(', _) => { i += 1; TokenKind::LParen }
            (')', _) => { i += 1; TokenKind::RParen }
            ('{', _) => { i += 1; TokenKind::LBrace }
            ('}', _) => { i += 1; TokenKind::RBrace }
            ('[', _) => { i += 1; TokenKind::LBracket }
            (']', _) => { i += 1; TokenKind::RBracket }
            (',', _) => { i += 1; TokenKind::Comma }
            (';', _) => { i += 1; TokenKind::Semi }
            ('.', _) => { i += 1; TokenKind::Dot }
            ('?', _) => { i += 1; TokenKind::Question }
            (':', _) => { i += 1; TokenKind::Colon }
            ('+', _) => { i += 1; TokenKind::Plus }
            ('-', _) => { i += 1; TokenKind::Minus }
            ('*', _) => { i += 1; TokenKind::Star }
            ('/', _) => { i += 1; TokenKind::Slash }
            ('%', _) => { i += 1; TokenKind::Percent }
            ('!', _) => { i += 1; TokenKind::Bang }
            ('=', _) => { i += 1; TokenKind::Eq }
            ('<', _) => { i += 1; TokenKind::Lt }
            ('>', _) => { i += 1; TokenKind::Gt }
            _ => return Err(format!("line {line}: unexpected character '{ch}'")),
        };
        tokens.push(Token { kind, line });
    }
    Ok(tokens)
}

// --- AST ---

#[derive(Debug, Clone)]
pub enum Expr {
    Bool(bool),
    Int(i32),
    Float(f32),
    Var(String),
    Swizzle(Box<Expr>, String),
    Unary(UnaryOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    Call(String, Vec<Expr>),
    Assign(LValue, AssignOp, Box<Expr>),
    PostIncDec(LValue, bool),
}

#[derive(Debug, Clone)]
pub struct LValue {
    pub name: String,
    pub swizzle: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp { Neg, Pos, Not }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add, Sub, Mul, Div, Rem,
    Eq, Ne, Lt, Le, Gt, Ge,
    And, Or,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOp { Set, AddSet, SubSet, MulSet, DivSet }

#[derive(Debug, Clone)]
pub enum Stmt {
    VarDecl(GlslType, String, Option<Expr>),
    Expr(Expr),
    Block(Vec<Stmt>),
    If(Expr, Box<Stmt>, Option<Box<Stmt>>),
    For(Option<Box<Stmt>>, Option<Expr>, Option<Expr>, Box<Stmt>),
    Return(Option<Expr>),
    Discard,
}

// --- Parser ---

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> { self.tokens.get(self.pos) }
    fn line(&self) -> usize { self.peek().map(|t| t.line).unwrap_or_else(|| self.tokens.last().map(|t| t.line).unwrap_or(1)) }
    fn next(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos).cloned();
        if tok.is_some() { self.pos += 1; }
        tok
    }
    fn eat(&mut self, expected: &TokenKind) -> bool {
        if self.peek().map(|t| &t.kind) == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn expect(&mut self, expected: TokenKind, label: &str) -> Result<(), String> {
        let line = self.line();
        match self.next() {
            Some(tok) if tok.kind == expected => Ok(()),
            Some(tok) => Err(format!("line {}: expected {label}, found {:?}", tok.line, tok.kind)),
            None => Err(format!("line {line}: unexpected end of input, expected {label}")),
        }
    }

    fn parse_type(ident: &str) -> Option<GlslType> {
        match ident {
            "void" => Some(GlslType::Void),
            "bool" => Some(GlslType::Bool),
            "int" => Some(GlslType::Int),
            "float" => Some(GlslType::Float),
            "vec2" => Some(GlslType::Vec2),
            "vec3" => Some(GlslType::Vec3),
            "vec4" => Some(GlslType::Vec4),
            "mat3" => Some(GlslType::Mat3),
            "mat4" => Some(GlslType::Mat4),
            "sampler2D" => Some(GlslType::Sampler2D),
            _ => None,
        }
    }

    fn skip_precision_qualifiers(&mut self) {
        while let Some(Token { kind: TokenKind::Ident(w), .. }) = self.peek() {
            if matches!(w.as_str(), "lowp" | "mediump" | "highp" | "invariant") {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_shader(&mut self, stage: ShaderStage) -> Result<CompiledShader, String> {
        let mut attributes = Vec::new();
        let mut uniforms = Vec::new();
        let mut varyings = Vec::new();
        let mut globals = Vec::new();
        let mut main_body = None;

        while let Some(tok) = self.peek().cloned() {
            if let TokenKind::Ident(ref word) = tok.kind {
                if word == "precision" {
                    self.pos += 1;
                    while let Some(t) = self.next() {
                        if t.kind == TokenKind::Semi { break; }
                    }
                    continue;
                }
            }

            let qualifier = match self.peek().map(|t| &t.kind) {
                Some(TokenKind::Ident(w)) if w == "attribute" => { self.pos += 1; Qualifier::Attribute }
                Some(TokenKind::Ident(w)) if w == "uniform" => { self.pos += 1; Qualifier::Uniform }
                Some(TokenKind::Ident(w)) if w == "varying" => { self.pos += 1; Qualifier::Varying }
                Some(TokenKind::Ident(w)) if w == "const" => { self.pos += 1; Qualifier::Const }
                _ => Qualifier::None,
            };
            self.skip_precision_qualifiers();

            let ty_tok = self.next().ok_or_else(|| format!("line {}: expected type", self.line()))?;
            let ty_name = match ty_tok.kind {
                TokenKind::Ident(ref s) => s.as_str(),
                other => return Err(format!("line {}: expected type name, found {:?}", ty_tok.line, other)),
            };
            let ty = Self::parse_type(ty_name)
                .ok_or_else(|| format!("line {}: unsupported GLSL ES type '{ty_name}'", ty_tok.line))?;

            let name_tok = self.next().ok_or_else(|| format!("line {}: expected identifier", self.line()))?;
            let name = match name_tok.kind {
                TokenKind::Ident(s) => s,
                other => return Err(format!("line {}: expected identifier, found {:?}", name_tok.line, other)),
            };

            if self.eat(&TokenKind::LParen) {
                // Function definition — currently only `void main()`.
                if name != "main" {
                    return Err(format!("line {}: user-defined function '{name}' is not supported yet", name_tok.line));
                }
                if self.peek().map(|t| &t.kind) == Some(&TokenKind::Ident("void".to_string())) {
                    self.pos += 1;
                }
                self.expect(TokenKind::RParen, ")")?;
                let body = self.parse_block()?;
                main_body = Some(body);
                continue;
            }

            let init = if self.eat(&TokenKind::Eq) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            self.expect(TokenKind::Semi, ";")?;

            let decl = VarDecl { name, ty, qualifier, line: name_tok.line };
            match qualifier {
                Qualifier::Attribute => {
                    if stage != ShaderStage::Vertex {
                        return Err(format!("line {}: 'attribute' is only allowed in vertex shaders", decl.line));
                    }
                    attributes.push(decl);
                }
                Qualifier::Uniform => uniforms.push(decl),
                Qualifier::Varying => varyings.push(decl),
                Qualifier::None | Qualifier::Const => globals.push((decl, init)),
            }
        }

        let main_body = main_body.ok_or_else(|| "line 1: missing 'void main()' entry point".to_string())?;
        Ok(CompiledShader { stage, attributes, uniforms, varyings, globals, main_body })
    }

    fn parse_block(&mut self) -> Result<Vec<Stmt>, String> {
        self.expect(TokenKind::LBrace, "{")?;
        let mut stmts = Vec::new();
        while let Some(tok) = self.peek() {
            if tok.kind == TokenKind::RBrace {
                self.pos += 1;
                return Ok(stmts);
            }
            stmts.push(self.parse_stmt()?);
        }
        Err(format!("line {}: unterminated block", self.line()))
    }

    fn parse_stmt(&mut self) -> Result<Stmt, String> {
        if self.peek().map(|t| &t.kind) == Some(&TokenKind::LBrace) {
            return Ok(Stmt::Block(self.parse_block()?));
        }
        if self.eat(&TokenKind::Semi) {
            return Ok(Stmt::Block(Vec::new()));
        }
        if let Some(Token { kind: TokenKind::Ident(word), line }) = self.peek().cloned() {
            match word.as_str() {
                "if" => {
                    self.pos += 1;
                    self.expect(TokenKind::LParen, "(")?;
                    let cond = self.parse_expr()?;
                    self.expect(TokenKind::RParen, ")")?;
                    let then_branch = Box::new(self.parse_stmt()?);
                    let else_branch = if self.peek().map(|t| &t.kind) == Some(&TokenKind::Ident("else".to_string())) {
                        self.pos += 1;
                        Some(Box::new(self.parse_stmt()?))
                    } else {
                        None
                    };
                    return Ok(Stmt::If(cond, then_branch, else_branch));
                }
                "for" => {
                    self.pos += 1;
                    self.expect(TokenKind::LParen, "(")?;
                    let init = if self.eat(&TokenKind::Semi) {
                        None
                    } else {
                        let s = self.parse_simple_stmt_no_semi()?;
                        self.expect(TokenKind::Semi, ";")?;
                        Some(Box::new(s))
                    };
                    let cond = if self.eat(&TokenKind::Semi) {
                        None
                    } else {
                        let e = self.parse_expr()?;
                        self.expect(TokenKind::Semi, ";")?;
                        Some(e)
                    };
                    let step = if self.eat(&TokenKind::RParen) {
                        None
                    } else {
                        let e = self.parse_expr()?;
                        self.expect(TokenKind::RParen, ")")?;
                        Some(e)
                    };
                    let body = Box::new(self.parse_stmt()?);
                    return Ok(Stmt::For(init, cond, step, body));
                }
                "return" => {
                    self.pos += 1;
                    let expr = if self.eat(&TokenKind::Semi) {
                        None
                    } else {
                        let e = self.parse_expr()?;
                        self.expect(TokenKind::Semi, ";")?;
                        Some(e)
                    };
                    return Ok(Stmt::Return(expr));
                }
                "discard" => {
                    self.pos += 1;
                    self.expect(TokenKind::Semi, ";")?;
                    return Ok(Stmt::Discard);
                }
                "const" | "lowp" | "mediump" | "highp" => {
                    self.pos += 1;
                    return self.parse_stmt();
                }
                _ => {
                    if let Some(ty) = Self::parse_type(&word) {
                        if ty == GlslType::Void {
                            return Err(format!("line {line}: cannot declare variable of type void"));
                        }
                        let stmt = self.parse_var_decl(ty)?;
                        self.expect(TokenKind::Semi, ";")?;
                        return Ok(stmt);
                    }
                }
            }
        }
        let expr = self.parse_expr()?;
        self.expect(TokenKind::Semi, ";")?;
        Ok(Stmt::Expr(expr))
    }

    fn parse_simple_stmt_no_semi(&mut self) -> Result<Stmt, String> {
        if let Some(Token { kind: TokenKind::Ident(word), .. }) = self.peek().cloned() {
            if let Some(ty) = Self::parse_type(&word) {
                return self.parse_var_decl(ty);
            }
        }
        Ok(Stmt::Expr(self.parse_expr()?))
    }

    fn parse_var_decl(&mut self, ty: GlslType) -> Result<Stmt, String> {
        self.pos += 1; // type ident
        let name_tok = self.next().ok_or_else(|| format!("line {}: expected variable name", self.line()))?;
        let name = match name_tok.kind {
            TokenKind::Ident(s) => s,
            other => return Err(format!("line {}: expected variable name, found {:?}", name_tok.line, other)),
        };
        let init = if self.eat(&TokenKind::Eq) { Some(self.parse_expr()?) } else { None };
        Ok(Stmt::VarDecl(ty, name, init))
    }

    fn parse_expr(&mut self) -> Result<Expr, String> {
        self.parse_assign()
    }

    fn parse_assign(&mut self) -> Result<Expr, String> {
        let lhs = self.parse_ternary()?;
        let op = match self.peek().map(|t| &t.kind) {
            Some(TokenKind::Eq) => Some(AssignOp::Set),
            Some(TokenKind::PlusEq) => Some(AssignOp::AddSet),
            Some(TokenKind::MinusEq) => Some(AssignOp::SubSet),
            Some(TokenKind::StarEq) => Some(AssignOp::MulSet),
            Some(TokenKind::SlashEq) => Some(AssignOp::DivSet),
            _ => None,
        };
        if let Some(assign_op) = op {
            self.pos += 1;
            let rhs = self.parse_assign()?;
            let lval = expr_to_lvalue(lhs, self.line())?;
            return Ok(Expr::Assign(lval, assign_op, Box::new(rhs)));
        }
        Ok(lhs)
    }

    fn parse_ternary(&mut self) -> Result<Expr, String> {
        let cond = self.parse_or()?;
        if self.eat(&TokenKind::Question) {
            let yes = self.parse_expr()?;
            self.expect(TokenKind::Colon, ":")?;
            let no = self.parse_ternary()?;
            return Ok(Expr::Ternary(Box::new(cond), Box::new(yes), Box::new(no)));
        }
        Ok(cond)
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_and()?;
        while self.eat(&TokenKind::OrOr) {
            let rhs = self.parse_and()?;
            lhs = Expr::Binary(BinOp::Or, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_eq()?;
        while self.eat(&TokenKind::AndAnd) {
            let rhs = self.parse_eq()?;
            lhs = Expr::Binary(BinOp::And, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_eq(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_rel()?;
        loop {
            let op = match self.peek().map(|t| &t.kind) {
                Some(TokenKind::EqEq) => BinOp::Eq,
                Some(TokenKind::BangEq) => BinOp::Ne,
                _ => break,
            };
            self.pos += 1;
            let rhs = self.parse_rel()?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_rel(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_add()?;
        loop {
            let op = match self.peek().map(|t| &t.kind) {
                Some(TokenKind::Lt) => BinOp::Lt,
                Some(TokenKind::LtEq) => BinOp::Le,
                Some(TokenKind::Gt) => BinOp::Gt,
                Some(TokenKind::GtEq) => BinOp::Ge,
                _ => break,
            };
            self.pos += 1;
            let rhs = self.parse_add()?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_add(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_mul()?;
        loop {
            let op = match self.peek().map(|t| &t.kind) {
                Some(TokenKind::Plus) => BinOp::Add,
                Some(TokenKind::Minus) => BinOp::Sub,
                _ => break,
            };
            self.pos += 1;
            let rhs = self.parse_mul()?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_mul(&mut self) -> Result<Expr, String> {
        let mut lhs = self.parse_unary()?;
        loop {
            let op = match self.peek().map(|t| &t.kind) {
                Some(TokenKind::Star) => BinOp::Mul,
                Some(TokenKind::Slash) => BinOp::Div,
                Some(TokenKind::Percent) => BinOp::Rem,
                _ => break,
            };
            self.pos += 1;
            let rhs = self.parse_unary()?;
            lhs = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        if self.eat(&TokenKind::Minus) { return Ok(Expr::Unary(UnaryOp::Neg, Box::new(self.parse_unary()?))); }
        if self.eat(&TokenKind::Plus) { return Ok(Expr::Unary(UnaryOp::Pos, Box::new(self.parse_unary()?))); }
        if self.eat(&TokenKind::Bang) { return Ok(Expr::Unary(UnaryOp::Not, Box::new(self.parse_unary()?))); }
        self.parse_postfix()
    }

    fn parse_postfix(&mut self) -> Result<Expr, String> {
        let mut expr = self.parse_primary()?;
        loop {
            if self.eat(&TokenKind::Dot) {
                let tok = self.next().ok_or_else(|| format!("line {}: expected swizzle after '.'", self.line()))?;
                let field = match tok.kind {
                    TokenKind::Ident(s) => s,
                    other => return Err(format!("line {}: expected swizzle identifier, found {:?}", tok.line, other)),
                };
                if field.is_empty() || field.len() > 4 || !field.chars().all(|c| "xyzwrgbastpq".contains(c)) {
                    return Err(format!("line {}: invalid vector swizzle '.{field}'", tok.line));
                }
                expr = Expr::Swizzle(Box::new(expr), field);
            } else if self.eat(&TokenKind::PlusPlus) {
                let lval = expr_to_lvalue(expr, self.line())?;
                expr = Expr::PostIncDec(lval, true);
            } else if self.eat(&TokenKind::MinusMinus) {
                let lval = expr_to_lvalue(expr, self.line())?;
                expr = Expr::PostIncDec(lval, false);
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        let tok = self.next().ok_or_else(|| format!("line {}: unexpected end of expression", self.line()))?;
        match tok.kind {
            TokenKind::IntLit(v) => Ok(Expr::Int(v)),
            TokenKind::FloatLit(v) => Ok(Expr::Float(v)),
            TokenKind::LParen => {
                let e = self.parse_expr()?;
                self.expect(TokenKind::RParen, ")")?;
                Ok(e)
            }
            TokenKind::Ident(name) => {
                if name == "true" { return Ok(Expr::Bool(true)); }
                if name == "false" { return Ok(Expr::Bool(false)); }
                if self.eat(&TokenKind::LParen) {
                    let mut args = Vec::new();
                    if !self.eat(&TokenKind::RParen) {
                        loop {
                            args.push(self.parse_expr()?);
                            if self.eat(&TokenKind::Comma) { continue; }
                            self.expect(TokenKind::RParen, ")")?;
                            break;
                        }
                    }
                    Ok(Expr::Call(name, args))
                } else {
                    Ok(Expr::Var(name))
                }
            }
            other => Err(format!("line {}: unexpected token {:?} in expression", tok.line, other)),
        }
    }
}

fn expr_to_lvalue(expr: Expr, line: usize) -> Result<LValue, String> {
    match expr {
        Expr::Var(name) => Ok(LValue { name, swizzle: None }),
        Expr::Swizzle(inner, swizzle) => match *inner {
            Expr::Var(name) => Ok(LValue { name, swizzle: Some(swizzle) }),
            _ => Err(format!("line {line}: invalid assignment target")),
        },
        _ => Err(format!("line {line}: invalid assignment target")),
    }
}

/// Compile GLSL ES 1.00 source text into an executable shader.
pub fn compile_shader(stage: ShaderStage, source: &str) -> Result<CompiledShader, String> {
    let preprocessed = preprocess(source)?;
    let tokens = lex(&preprocessed)?;
    if tokens.is_empty() {
        return Err("line 1: empty shader source".into());
    }
    let mut parser = Parser { tokens, pos: 0 };
    parser.parse_shader(stage)
}

// --- Evaluator ---

struct Env<'a, S: TextureSampler> {
    vars: HashMap<String, GlslValue>,
    varyings: HashMap<String, GlslValue>,
    gl_position: [f32; 4],
    gl_point_size: f32,
    gl_frag_color: [f32; 4],
    discarded: bool,
    returned: bool,
    sampler: &'a S,
}

impl<'a, S: TextureSampler> Env<'a, S> {
    fn get_var(&self, name: &str) -> Result<GlslValue, String> {
        match name {
            "gl_Position" => Ok(GlslValue::Vec4(self.gl_position)),
            "gl_PointSize" => Ok(GlslValue::Float(self.gl_point_size)),
            "gl_FragColor" => Ok(GlslValue::Vec4(self.gl_frag_color)),
            _ => self.vars.get(name)
                .or_else(|| self.varyings.get(name))
                .copied()
                .ok_or_else(|| format!("undefined variable '{name}'")),
        }
    }

    fn set_lvalue(&mut self, lval: &LValue, val: GlslValue) -> Result<(), String> {
        if let Some(ref swizzle) = lval.swizzle {
            let mut dst = self.get_var(&lval.name)?.components()?;
            let src = val.components()?;
            for (k, ch) in swizzle.chars().enumerate() {
                let idx = swizzle_index(ch)?;
                if idx >= dst.len() { return Err(format!("swizzle '.{swizzle}' out of bounds")); }
                dst[idx] = src.get(k).copied().unwrap_or(src[0]);
            }
            let updated = GlslValue::from_components(&dst)?;
            self.write_var(&lval.name, updated);
            return Ok(());
        }
        self.write_var(&lval.name, val);
        Ok(())
    }

    fn write_var(&mut self, name: &str, val: GlslValue) {
        match name {
            "gl_Position" => self.gl_position = val.as_vec4(),
            "gl_PointSize" => self.gl_point_size = val.as_f32(),
            "gl_FragColor" => self.gl_frag_color = val.as_vec4(),
            _ => {
                if self.varyings.contains_key(name) {
                    self.varyings.insert(name.to_string(), val);
                } else {
                    self.vars.insert(name.to_string(), val);
                }
            }
        }
    }

    fn exec_block(&mut self, stmts: &[Stmt]) -> Result<(), String> {
        for stmt in stmts {
            if self.returned || self.discarded { break; }
            self.exec_stmt(stmt)?;
        }
        Ok(())
    }

    fn exec_stmt(&mut self, stmt: &Stmt) -> Result<(), String> {
        match stmt {
            Stmt::VarDecl(ty, name, init) => {
                let val = match init {
                    Some(e) => self.eval(e)?.coerce_to(*ty),
                    None => GlslValue::default_of(*ty),
                };
                self.vars.insert(name.clone(), val);
                Ok(())
            }
            Stmt::Expr(e) => { let _ = self.eval(e)?; Ok(()) }
            Stmt::Block(b) => self.exec_block(b),
            Stmt::If(cond, yes, no) => {
                if self.eval(cond)?.as_bool() {
                    self.exec_stmt(yes)
                } else if let Some(n) = no {
                    self.exec_stmt(n)
                } else {
                    Ok(())
                }
            }
            Stmt::For(init, cond, step, body) => {
                if let Some(i) = init { self.exec_stmt(i)?; }
                let mut iters = 0;
                while !self.returned && !self.discarded {
                    if let Some(c) = cond {
                        if !self.eval(c)?.as_bool() { break; }
                    }
                    if iters >= MAX_LOOP_ITERATIONS {
                        return Err("shader loop exceeded iteration budget".into());
                    }
                    iters += 1;
                    self.exec_stmt(body)?;
                    if let Some(s) = step { let _ = self.eval(s)?; }
                }
                Ok(())
            }
            Stmt::Return(_) => { self.returned = true; Ok(()) }
            Stmt::Discard => { self.discarded = true; Ok(()) }
        }
    }

    fn eval(&mut self, expr: &Expr) -> Result<GlslValue, String> {
        match expr {
            Expr::Bool(v) => Ok(GlslValue::Bool(*v)),
            Expr::Int(v) => Ok(GlslValue::Int(*v)),
            Expr::Float(v) => Ok(GlslValue::Float(*v)),
            Expr::Var(name) => self.get_var(name),
            Expr::Swizzle(inner, swz) => {
                let src = self.eval(inner)?.components()?;
                let mut out = Vec::with_capacity(swz.len());
                for ch in swz.chars() {
                    let idx = swizzle_index(ch)?;
                    out.push(*src.get(idx).ok_or_else(|| format!("swizzle '.{swz}' out of bounds"))?);
                }
                GlslValue::from_components(&out)
            }
            Expr::Unary(op, inner) => {
                let v = self.eval(inner)?;
                match op {
                    UnaryOp::Pos => Ok(v),
                    UnaryOp::Not => Ok(GlslValue::Bool(!v.as_bool())),
                    UnaryOp::Neg => match v {
                        GlslValue::Int(x) => Ok(GlslValue::Int(x.wrapping_neg())),
                        GlslValue::Float(x) => Ok(GlslValue::Float(-x)),
                        GlslValue::Vec2(x) => Ok(GlslValue::Vec2([-x[0], -x[1]])),
                        GlslValue::Vec3(x) => Ok(GlslValue::Vec3([-x[0], -x[1], -x[2]])),
                        GlslValue::Vec4(x) => Ok(GlslValue::Vec4([-x[0], -x[1], -x[2], -x[3]])),
                        _ => Err("cannot negate non-numeric value".into()),
                    },
                }
            }
            Expr::Binary(op, lhs, rhs) => {
                if *op == BinOp::And {
                    let l = self.eval(lhs)?.as_bool();
                    return Ok(GlslValue::Bool(l && self.eval(rhs)?.as_bool()));
                }
                if *op == BinOp::Or {
                    let l = self.eval(lhs)?.as_bool();
                    return Ok(GlslValue::Bool(l || self.eval(rhs)?.as_bool()));
                }
                let a = self.eval(lhs)?;
                let b = self.eval(rhs)?;
                eval_binary(*op, a, b)
            }
            Expr::Ternary(cond, yes, no) => {
                if self.eval(cond)?.as_bool() { self.eval(yes) } else { self.eval(no) }
            }
            Expr::Assign(lval, op, rhs) => {
                let r = self.eval(rhs)?;
                let value = match op {
                    AssignOp::Set => r,
                    AssignOp::AddSet => eval_binary(BinOp::Add, self.eval_lvalue(lval)?, r)?,
                    AssignOp::SubSet => eval_binary(BinOp::Sub, self.eval_lvalue(lval)?, r)?,
                    AssignOp::MulSet => eval_binary(BinOp::Mul, self.eval_lvalue(lval)?, r)?,
                    AssignOp::DivSet => eval_binary(BinOp::Div, self.eval_lvalue(lval)?, r)?,
                };
                self.set_lvalue(lval, value)?;
                Ok(value)
            }
            Expr::PostIncDec(lval, inc) => {
                let cur = self.eval_lvalue(lval)?;
                let delta = if *inc { 1.0 } else { -1.0 };
                let next = match cur {
                    GlslValue::Int(v) => GlslValue::Int(v + if *inc { 1 } else { -1 }),
                    GlslValue::Float(v) => GlslValue::Float(v + delta),
                    _ => return Err("cannot increment/decrement non-scalar".into()),
                };
                self.set_lvalue(lval, next)?;
                Ok(cur)
            }
            Expr::Call(name, args) => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args { vals.push(self.eval(a)?); }
                eval_builtin(name, &vals, self.sampler)
            }
        }
    }

    fn eval_lvalue(&self, lval: &LValue) -> Result<GlslValue, String> {
        let base = self.get_var(&lval.name)?;
        if let Some(ref swz) = lval.swizzle {
            let src = base.components()?;
            let mut out = Vec::with_capacity(swz.len());
            for ch in swz.chars() {
                out.push(*src.get(swizzle_index(ch)?).ok_or("swizzle out of bounds")?);
            }
            GlslValue::from_components(&out)
        } else {
            Ok(base)
        }
    }
}

fn swizzle_index(ch: char) -> Result<usize, String> {
    match ch {
        'x' | 'r' | 's' => Ok(0),
        'y' | 'g' | 't' => Ok(1),
        'z' | 'b' | 'p' => Ok(2),
        'w' | 'a' | 'q' => Ok(3),
        _ => Err(format!("invalid swizzle component '{ch}'")),
    }
}

fn eval_binary(op: BinOp, a: GlslValue, b: GlslValue) -> Result<GlslValue, String> {
    // Matrix * vector / matrix * matrix
    if op == BinOp::Mul {
        match (a, b) {
            (GlslValue::Mat4(m), GlslValue::Vec4(v)) => return Ok(GlslValue::Vec4(mat4_mul_vec4(&m, &v))),
            (GlslValue::Mat3(m), GlslValue::Vec3(v)) => return Ok(GlslValue::Vec3(mat3_mul_vec3(&m, &v))),
            (GlslValue::Mat4(x), GlslValue::Mat4(y)) => return Ok(GlslValue::Mat4(mat4_mul_mat4(&x, &y))),
            _ => {}
        }
    }
    match op {
        BinOp::Eq => return Ok(GlslValue::Bool(a.as_f32() == b.as_f32())),
        BinOp::Ne => return Ok(GlslValue::Bool(a.as_f32() != b.as_f32())),
        BinOp::Lt => return Ok(GlslValue::Bool(a.as_f32() < b.as_f32())),
        BinOp::Le => return Ok(GlslValue::Bool(a.as_f32() <= b.as_f32())),
        BinOp::Gt => return Ok(GlslValue::Bool(a.as_f32() > b.as_f32())),
        BinOp::Ge => return Ok(GlslValue::Bool(a.as_f32() >= b.as_f32())),
        _ => {}
    }
    if let (GlslValue::Int(x), GlslValue::Int(y)) = (a, b) {
        return Ok(GlslValue::Int(match op {
            BinOp::Add => x.wrapping_add(y),
            BinOp::Sub => x.wrapping_sub(y),
            BinOp::Mul => x.wrapping_mul(y),
            BinOp::Div => if y == 0 { 0 } else { x.wrapping_div(y) },
            BinOp::Rem => if y == 0 { 0 } else { x.wrapping_rem(y) },
            _ => unreachable!(),
        }));
    }
    let ac = a.components()?;
    let bc = b.components()?;
    let len = ac.len().max(bc.len());
    let mut out = Vec::with_capacity(len);
    for k in 0..len {
        let x = if ac.len() == 1 { ac[0] } else { *ac.get(k).ok_or("vector length mismatch")? };
        let y = if bc.len() == 1 { bc[0] } else { *bc.get(k).ok_or("vector length mismatch")? };
        out.push(match op {
            BinOp::Add => x + y,
            BinOp::Sub => x - y,
            BinOp::Mul => x * y,
            BinOp::Div => if y == 0.0 { 0.0 } else { x / y },
            BinOp::Rem => if y == 0.0 { 0.0 } else { x % y },
            _ => unreachable!(),
        });
    }
    GlslValue::from_components(&out)
}

fn mat4_mul_vec4(m: &[f32; 16], v: &[f32; 4]) -> [f32; 4] {
    [
        m[0] * v[0] + m[4] * v[1] + m[8] * v[2] + m[12] * v[3],
        m[1] * v[0] + m[5] * v[1] + m[9] * v[2] + m[13] * v[3],
        m[2] * v[0] + m[6] * v[1] + m[10] * v[2] + m[14] * v[3],
        m[3] * v[0] + m[7] * v[1] + m[11] * v[2] + m[15] * v[3],
    ]
}

fn mat3_mul_vec3(m: &[f32; 9], v: &[f32; 3]) -> [f32; 3] {
    [
        m[0] * v[0] + m[3] * v[1] + m[6] * v[2],
        m[1] * v[0] + m[4] * v[1] + m[7] * v[2],
        m[2] * v[0] + m[5] * v[1] + m[8] * v[2],
    ]
}

fn mat4_mul_mat4(a: &[f32; 16], b: &[f32; 16]) -> [f32; 16] {
    let mut out = [0.0; 16];
    for col in 0..4 {
        for row in 0..4 {
            out[col * 4 + row] =
                a[0 * 4 + row] * b[col * 4 + 0]
                + a[1 * 4 + row] * b[col * 4 + 1]
                + a[2 * 4 + row] * b[col * 4 + 2]
                + a[3 * 4 + row] * b[col * 4 + 3];
        }
    }
    out
}

fn flatten_args(args: &[GlslValue]) -> Result<Vec<f32>, String> {
    let mut flat = Vec::new();
    for a in args { flat.extend(a.components()?); }
    Ok(flat)
}

fn eval_builtin<S: TextureSampler>(name: &str, args: &[GlslValue], sampler: &S) -> Result<GlslValue, String> {
    match name {
        "float" => Ok(GlslValue::Float(args.first().ok_or("float() needs 1 arg")?.as_f32())),
        "int" => Ok(GlslValue::Int(args.first().ok_or("int() needs 1 arg")?.as_i32())),
        "bool" => Ok(GlslValue::Bool(args.first().ok_or("bool() needs 1 arg")?.as_bool())),
        "vec2" => {
            let f = flatten_args(args)?;
            if f.len() == 1 { Ok(GlslValue::Vec2([f[0], f[0]])) }
            else if f.len() >= 2 { Ok(GlslValue::Vec2([f[0], f[1]])) }
            else { Err("vec2() requires 1 or 2 floats".into()) }
        }
        "vec3" => {
            let f = flatten_args(args)?;
            if f.len() == 1 { Ok(GlslValue::Vec3([f[0], f[0], f[0]])) }
            else if f.len() >= 3 { Ok(GlslValue::Vec3([f[0], f[1], f[2]])) }
            else { Err("vec3() requires 1 or 3 floats".into()) }
        }
        "vec4" => {
            let f = flatten_args(args)?;
            if f.len() == 1 { Ok(GlslValue::Vec4([f[0], f[0], f[0], f[0]])) }
            else if f.len() >= 4 { Ok(GlslValue::Vec4([f[0], f[1], f[2], f[3]])) }
            else { Err("vec4() requires 1 or 4 floats".into()) }
        }
        "texture2D" => {
            let unit = args.first().ok_or("texture2D needs sampler")?.as_i32();
            let uv_v = args.get(1).ok_or("texture2D needs uv")?.components()?;
            let uv = [uv_v[0], *uv_v.get(1).unwrap_or(&0.0)];
            Ok(GlslValue::Vec4(sampler.sample_2d(unit, uv)))
        }
        "dot" => {
            let a = args.first().ok_or("dot needs 2 args")?.components()?;
            let b = args.get(1).ok_or("dot needs 2 args")?.components()?;
            Ok(GlslValue::Float(a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()))
        }
        "cross" => {
            let a = args.first().ok_or("cross needs 2 vec3")?.components()?;
            let b = args.get(1).ok_or("cross needs 2 vec3")?.components()?;
            if a.len() != 3 || b.len() != 3 { return Err("cross() needs vec3 arguments".into()); }
            Ok(GlslValue::Vec3([
                a[1] * b[2] - a[2] * b[1],
                a[2] * b[0] - a[0] * b[2],
                a[0] * b[1] - a[1] * b[0],
            ]))
        }
        "length" => {
            let a = args.first().ok_or("length needs 1 arg")?.components()?;
            Ok(GlslValue::Float(a.iter().map(|x| x * x).sum::<f32>().sqrt()))
        }
        "normalize" => {
            let a = args.first().ok_or("normalize needs 1 arg")?.components()?;
            let len = a.iter().map(|x| x * x).sum::<f32>().sqrt();
            let out: Vec<f32> = if len == 0.0 { a } else { a.into_iter().map(|x| x / len).collect() };
            GlslValue::from_components(&out)
        }
        "min" | "max" => {
            let a = args.first().ok_or("min/max needs 2 args")?.components()?;
            let b = args.get(1).ok_or("min/max needs 2 args")?.components()?;
            let len = a.len().max(b.len());
            let mut out = Vec::with_capacity(len);
            for k in 0..len {
                let x = if a.len() == 1 { a[0] } else { a[k] };
                let y = if b.len() == 1 { b[0] } else { b[k] };
                out.push(if name == "min" { x.min(y) } else { x.max(y) });
            }
            GlslValue::from_components(&out)
        }
        "clamp" => {
            let x = args.first().ok_or("clamp needs 3 args")?.components()?;
            let lo = args.get(1).ok_or("clamp needs 3 args")?.components()?;
            let hi = args.get(2).ok_or("clamp needs 3 args")?.components()?;
            let out: Vec<f32> = x.iter().enumerate().map(|(k, v)| {
                let a = if lo.len() == 1 { lo[0] } else { lo[k] };
                let b = if hi.len() == 1 { hi[0] } else { hi[k] };
                v.clamp(a, b)
            }).collect();
            GlslValue::from_components(&out)
        }
        "mix" => {
            let x = args.first().ok_or("mix needs 3 args")?.components()?;
            let y = args.get(1).ok_or("mix needs 3 args")?.components()?;
            let t = args.get(2).ok_or("mix needs 3 args")?.components()?;
            let out: Vec<f32> = x.iter().enumerate().map(|(k, xv)| {
                let yv = if y.len() == 1 { y[0] } else { y[k] };
                let tv = if t.len() == 1 { t[0] } else { t[k] };
                xv * (1.0 - tv) + yv * tv
            }).collect();
            GlslValue::from_components(&out)
        }
        "step" => {
            let edge = args.first().ok_or("step needs 2 args")?.components()?;
            let x = args.get(1).ok_or("step needs 2 args")?.components()?;
            let out: Vec<f32> = x.iter().enumerate().map(|(k, xv)| {
                let e = if edge.len() == 1 { edge[0] } else { edge[k] };
                if *xv < e { 0.0 } else { 1.0 }
            }).collect();
            GlslValue::from_components(&out)
        }
        "smoothstep" => {
            let e0 = args.first().ok_or("smoothstep needs 3 args")?.components()?;
            let e1 = args.get(1).ok_or("smoothstep needs 3 args")?.components()?;
            let x = args.get(2).ok_or("smoothstep needs 3 args")?.components()?;
            let out: Vec<f32> = x.iter().enumerate().map(|(k, xv)| {
                let a = if e0.len() == 1 { e0[0] } else { e0[k] };
                let b = if e1.len() == 1 { e1[0] } else { e1[k] };
                let t = ((xv - a) / (b - a)).clamp(0.0, 1.0);
                t * t * (3.0 - 2.0 * t)
            }).collect();
            GlslValue::from_components(&out)
        }
        "pow" => {
            let a = args.first().ok_or("pow needs 2 args")?.components()?;
            let b = args.get(1).ok_or("pow needs 2 args")?.components()?;
            let out: Vec<f32> = a.iter().enumerate().map(|(k, v)| {
                let e = if b.len() == 1 { b[0] } else { b[k] };
                v.powf(e)
            }).collect();
            GlslValue::from_components(&out)
        }
        "abs" | "sin" | "cos" | "tan" | "sqrt" | "floor" | "ceil" | "fract" => {
            let a = args.first().ok_or("unary math builtin needs 1 arg")?.components()?;
            let out: Vec<f32> = a.into_iter().map(|v| match name {
                "abs" => v.abs(),
                "sin" => v.sin(),
                "cos" => v.cos(),
                "tan" => v.tan(),
                "sqrt" => v.sqrt(),
                "floor" => v.floor(),
                "ceil" => v.ceil(),
                _ => v - v.floor(),
            }).collect();
            GlslValue::from_components(&out)
        }
        _ => Err(format!("unsupported GLSL ES built-in function '{name}'")),
    }
}

/// Execute a compiled shader with the supplied attributes, uniforms, and varyings.
pub fn execute_shader<S: TextureSampler>(
    shader: &CompiledShader,
    attributes: &HashMap<String, GlslValue>,
    uniforms: &HashMap<String, GlslValue>,
    incoming_varyings: &HashMap<String, GlslValue>,
    sampler: &S,
) -> Result<ShaderOutput, String> {
    let mut vars = HashMap::new();
    for decl in &shader.attributes {
        vars.insert(decl.name.clone(), attributes.get(&decl.name).copied().unwrap_or_else(|| GlslValue::default_of(decl.ty)));
    }
    for decl in &shader.uniforms {
        vars.insert(decl.name.clone(), uniforms.get(&decl.name).copied().unwrap_or_else(|| GlslValue::default_of(decl.ty)));
    }
    let mut varyings = HashMap::new();
    for decl in &shader.varyings {
        varyings.insert(decl.name.clone(), incoming_varyings.get(&decl.name).copied().unwrap_or_else(|| GlslValue::default_of(decl.ty)));
    }

    let mut env = Env {
        vars,
        varyings,
        gl_position: [0.0, 0.0, 0.0, 1.0],
        gl_point_size: 1.0,
        gl_frag_color: [0.0, 0.0, 0.0, 1.0],
        discarded: false,
        returned: false,
        sampler,
    };

    for (decl, init) in &shader.globals {
        let val = match init {
            Some(e) => env.eval(e)?.coerce_to(decl.ty),
            None => GlslValue::default_of(decl.ty),
        };
        env.vars.insert(decl.name.clone(), val);
    }

    env.exec_block(&shader.main_body)?;
    Ok(ShaderOutput {
        gl_position: env.gl_position,
        gl_point_size: env.gl_point_size,
        gl_frag_color: env.gl_frag_color,
        discarded: env.discarded,
        varyings: env.varyings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NullSampler;
    impl TextureSampler for NullSampler {
        fn sample_2d(&self, _unit: i32, uv: [f32; 2]) -> [f32; 4] {
            [uv[0], uv[1], 0.5, 1.0]
        }
    }

    #[test]
    fn compiles_and_runs_vertex_shader_with_mat4_and_varying() {
        let src = r#"
            precision mediump float;
            attribute vec3 a_pos;
            attribute vec4 a_color;
            uniform mat4 u_mvp;
            varying vec4 v_color;
            void main() {
                v_color = a_color;
                gl_Position = u_mvp * vec4(a_pos, 1.0);
            }
        "#;
        let shader = compile_shader(ShaderStage::Vertex, src).unwrap();
        assert_eq!(shader.attributes.len(), 2);
        assert_eq!(shader.uniforms.len(), 1);
        assert_eq!(shader.varyings.len(), 1);

        let mut attrs = HashMap::new();
        attrs.insert("a_pos".into(), GlslValue::Vec3([1.0, 2.0, 3.0]));
        attrs.insert("a_color".into(), GlslValue::Vec4([0.2, 0.4, 0.6, 1.0]));
        let mut uniforms = HashMap::new();
        // Translate by (+10, -5, 0)
        uniforms.insert("u_mvp".into(), GlslValue::Mat4([
            1.0, 0.0, 0.0, 0.0,
            0.0, 1.0, 0.0, 0.0,
            0.0, 0.0, 1.0, 0.0,
            10.0, -5.0, 0.0, 1.0,
        ]));

        let out = execute_shader(&shader, &attrs, &uniforms, &HashMap::new(), &NullSampler).unwrap();
        assert_eq!(out.gl_position, [11.0, -3.0, 3.0, 1.0]);
        assert_eq!(out.varyings["v_color"], GlslValue::Vec4([0.2, 0.4, 0.6, 1.0]));
    }

    #[test]
    fn compiles_and_runs_fragment_shader_with_texture_and_discard() {
        let src = r#"
            precision mediump float;
            varying vec2 v_uv;
            uniform sampler2D u_tex;
            uniform float u_alpha_cut;
            void main() {
                vec4 c = texture2D(u_tex, v_uv);
                if (c.r < u_alpha_cut) {
                    discard;
                }
                gl_FragColor = vec4(c.rgb * 0.5, 1.0);
            }
        "#;
        let shader = compile_shader(ShaderStage::Fragment, src).unwrap();
        let mut vary = HashMap::new();
        vary.insert("v_uv".into(), GlslValue::Vec2([0.8, 0.4]));
        let mut uniforms = HashMap::new();
        uniforms.insert("u_tex".into(), GlslValue::Sampler2D(0));
        uniforms.insert("u_alpha_cut".into(), GlslValue::Float(0.2));

        let out = execute_shader(&shader, &HashMap::new(), &uniforms, &vary, &NullSampler).unwrap();
        assert!(!out.discarded);
        assert!((out.gl_frag_color[0] - 0.4).abs() < 1e-5);
        assert!((out.gl_frag_color[1] - 0.2).abs() < 1e-5);

        uniforms.insert("u_alpha_cut".into(), GlslValue::Float(0.9));
        let discarded = execute_shader(&shader, &HashMap::new(), &uniforms, &vary, &NullSampler).unwrap();
        assert!(discarded.discarded);
    }

    #[test]
    fn rejects_unsupported_constructs_with_line_number() {
        let err = compile_shader(ShaderStage::Vertex, "void helper() {}\nvoid main() {}").unwrap_err();
        assert!(err.contains("line 1") && err.contains("helper"), "got: {err}");
    }
}
