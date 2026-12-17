//! `tests/common/` 的入口。
//!
//! ⚠️ **每个 `tests/*.rs` 是独立编译的测试二进制**，所以共享模块必须经过这样一个 `mod.rs`
//! 被 `mod common;` 引进来；只放一个文件、别的测试直接 `include!` 会让"同一份代码在几个
//! 二进制里各编译一份"这件事变得不显式（而它有一个真实后果：`#![allow(dead_code)]` 是必需的
//! —— 某个二进制只用其中一半的 helper 是完全正常的）。

pub mod fake_relay;
