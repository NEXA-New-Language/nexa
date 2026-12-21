pub mod aarch64;
pub mod macos;
pub mod macos_arm;
pub mod win64;
pub mod x86_64;
pub use aarch64::AArch64CodeGen;
pub use macos::MacosCodeGen;
pub use macos_arm::MacosArmCodeGen;
pub use win64::Win64CodeGen;
pub use x86_64::X86_64CodeGen;

/// The source-location prefix a runtime error prints before its message:
/// `main.nexa:3:7: `, matching the `file:line:col` shape of compile-time
/// diagnostics. Only the file's base name is embedded in the binary: the
/// full build path would leak the builder's directory layout (and user
/// name) into every distributed program, and the base name plus line is
/// what tells two files apart in the common import case. Two imported
/// files that share a base name in different directories still print the
/// same prefix; that ambiguity is accepted for the privacy trade.
pub(crate) fn error_location(file: &str, span: crate::span::Span) -> String {
    let base = file
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(file);
    format!("{}:{}:{}: ", base, span.line, span.col)
}
