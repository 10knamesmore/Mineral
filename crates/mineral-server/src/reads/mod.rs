//! 按来源限制并发，并在刷新时取消过期的详情读取。

mod collection;
mod source;

pub(crate) use source::SourceReads;
