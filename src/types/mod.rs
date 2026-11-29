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
    Function { params: Vec<Type>, ret: Box<Type> },
}
