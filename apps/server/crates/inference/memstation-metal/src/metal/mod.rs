//! Pure-Rust Apple Silicon `objc2-metal` GPU backend.

pub mod device;
pub mod runner;
pub mod shaders;

pub use device::{MetalBuffer, MetalContext};
pub use runner::{KernelMode, KvCachePrefix, KvLayerBuffers, MetalCausalRunner};
