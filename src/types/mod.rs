#[derive(Debug, Clone, PartialEq, Eq)]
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
    Function { params: Vec<Type>, ret: Box<Type> },
}
