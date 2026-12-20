//! daemon 共享曲库，负责目录读取、聚合与重放。

mod catalog;
mod collections;

pub(crate) use catalog::Library;
