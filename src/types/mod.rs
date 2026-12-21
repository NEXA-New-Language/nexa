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
    /// A named enum type (`enum Screen { List, Stats }`), with its type
    /// arguments (empty for a non-generic enum; generic enums arrive
    /// with Option/Result). The value is a pointer to a heap block
    /// `[refcount][tag][payload...]`; a payload-less variant is an
    /// immortal singleton block (refcount 0), like a string literal, so
    /// a payload-less enum allocates nothing.
    Enum(String, Vec<Type>),
    /// A generic enum's type parameter (`T` in `enum Option<T>`),
    /// appearing only inside that enum's declaration until a use
    /// site substitutes concrete type arguments. Never reaches
    /// code generation.
    Param(String),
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

impl Type {
    /// Whether values of this type are heap pointers managed by
    /// reference counting (the refcount lives at ptr-8, 0 = immortal):
    /// strings, structs, arrays and enums. Everything else is a plain
    /// word. All ownership decisions (retain on copy, release at scope
    /// exit) key off this one predicate.
    pub fn is_heap(&self) -> bool {
        matches!(
            self,
            Type::String | Type::Struct(_) | Type::Array(_) | Type::Enum(_, _)
        )
    }
}

// Hand-written so diagnostics read as the programmer wrote them
// (`Int`, `Array(Int)`, `Point`, `Option<Int>`) while an inference
// variable reads as `unknown` instead of leaking its internal id.
impl fmt::Debug for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Type::Int => write!(f, "Int"),
            Type::Float => write!(f, "Float"),
            Type::String => write!(f, "String"),
            Type::Bool => write!(f, "Bool"),
            Type::Void => write!(f, "Void"),
            Type::Struct(name) => write!(f, "{}", name),
            Type::Array(elem) => write!(f, "Array({:?})", elem),
            Type::Enum(name, args) => {
                if args.is_empty() {
                    write!(f, "{}", name)
                } else {
                    write!(f, "{}<", name)?;
                    for (i, arg) in args.iter().enumerate() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "{:?}", arg)?;
                    }
                    write!(f, ">")
                }
            }
            Type::Function { params, ret } => {
                write!(f, "Function {{ params: {:?}, ret: {:?} }}", params, ret)
            }
            Type::Param(name) => write!(f, "{}", name),
            Type::Unknown(_) => write!(f, "unknown"),
        }
    }
}
