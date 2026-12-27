//! 0.9.27：自动钓鱼整块移除。
//!
//! 原实现（0.9.24 的三态 IDLE/CASTING/WAITING + 0.9.26 的位置判据）已不参与
//! 编译，源码留档在 `work\retired\sight-fish-0.9.26.rs`；`fish` 开关也从设置里
//! 删掉了。`lib.rs` 里已经没有 `mod fish;`，这个文件现在只是占位。
