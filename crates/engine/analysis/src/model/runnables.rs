use rg_ir_model::Span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnableKind {
    Main,
    Test { path: String, ignored: bool },
    TestModule { path: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runnable {
    pub span: Span,
    pub selection_span: Span,
    pub kind: RunnableKind,
}
