//! Tile Expansion Pass — 统一委托至 `karte_gir::tile_expansion`
//!
//! 保留 `karte_gpu::{TileExpander, TileConfig}` 公共 API，彻底消除与 `karte-gir` 的双实现分歧。

use karte_gir::{GirFunction, GirProgram};

pub use karte_gir::tile_expansion::TileConfig;

/// Tile 展开器（委托给 `karte_gir::tile_expansion::TileExpander`）
#[derive(Debug, Clone)]
pub struct TileExpander {
    inner: karte_gir::tile_expansion::TileExpander,
}

impl TileExpander {
    /// 使用显式 `TileConfig` 创建展开器（展开时实际应用 `tile_rows`/`tile_cols`/`tile_k`）
    pub fn new(config: TileConfig) -> Self {
        Self {
            inner: karte_gir::tile_expansion::TileExpander::with_config(config),
        }
    }

    /// 使用默认展开策略（保留指令自身 tile 维度）
    pub fn with_default() -> Self {
        Self {
            inner: karte_gir::tile_expansion::TileExpander::with_default(),
        }
    }

    /// 获取当前配置
    pub fn config(&self) -> TileConfig {
        self.inner.config()
    }

    /// 展开单个 kernel
    pub fn expand_kernel(&self, func: &GirFunction) -> GirFunction {
        self.inner.expand_kernel(func)
    }

    /// 展开整个 GIR 程序
    pub fn expand_program(&self, prog: &GirProgram) -> GirProgram {
        self.inner.expand_program(prog)
    }
}

impl Default for TileExpander {
    fn default() -> Self {
        Self::with_default()
    }
}
