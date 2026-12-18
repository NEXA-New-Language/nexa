use std::fmt;

#[derive(Clone, PartialEq, Eq)]
pub enum Type {
    Int,
    Float,
    String,
    Bool,
    Void,
    /// A named struct type (`struct Point { ... }`); the value is a
    /// pointer to a heap block holding the fields in declaration order.
    Struct(String),
    /// A fixed-size heap array: `[1, 2, 3]` is `Array(Int)`, and nested
    /// arrays nest (`[[1, 2], [3]]` is `Array(Array(Int))`). The elements
    /// live behind a 24-byte header (len, capacity, refcount); the value
    /// is the data pointer, so `len()` reads the length from the header.
    /// Arrays are reference-counted like strings and structs: a fresh
    /// literal starts at 1, `__nexa_retain` bumps it, and the
    /// element-aware `__nexa_release_array_<Elem>` helper frees it (and
    /// its heap elements) at 0.
    Array(Box<Type>),
    Function {
        params: Vec<Type>,
        ret: Box<Type>,
    },
    /// An inference variable, created for the element type of an empty
    /// array literal (`[]` is `Array(Unknown(id))`). Semantic analysis
    /// binds it by unification — the first `append`, an assignment, or
    /// another use that pins the element type — and rewrites every
    /// recorded type before returning, so an `Unknown` never reaches
    /// code generation: one that is still unbound at the end of
    /// analysis is an error at the literal. The id distinguishes
    /// separate empty literals whose element types are inferred
    /// independently.
    Unknown(u32),
}

// Hand-written so diagnostics keep the derived format for real types
// (`Int`, `Array(Int)`, `Struct("Point")`) while an inference variable
// reads as `unknown` instead of leaking its internal id.
impl fmt::Debug for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Type::Int => write!(f, "Int"),
            Type::Float => write!(f, "Float"),
            Type::String => write!(f, "String"),
            Type::Bool => write!(f, "Bool"),
            Type::Void => write!(f, "Void"),
            Type::Struct(name) => write!(f, "Struct({:?})", name),
            Type::Array(elem) => write!(f, "Array({:?})", elem),
            Type::Function { params, ret } => {
                write!(f, "Function {{ params: {:?}, ret: {:?} }}", params, ret)
            }
            Type::Unknown(_) => write!(f, "unknown"),
        }
    }
}
