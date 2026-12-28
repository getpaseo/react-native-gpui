// core-private: the caret, the selection and the focus handle are `RNNodeView`
// core-private: the caret geometry comes from `crate::text`, which is core's own.

pub(crate) mod history;
pub(crate) mod input;
pub(crate) mod keymap;
pub(crate) mod layout;
pub(crate) mod render;
pub(crate) mod text_nav;

#[cfg(test)]
mod tests;
