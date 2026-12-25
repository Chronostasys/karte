use karte_ir_codec::{IrDisplay, IrParse};
use karte_lir::optimization_pipeline::OptimizationLevel;
use karte_lir::LirProgram;
use karte_mir::MirProgram;
use std::collections::hash_map::DefaultHasher;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 二进制缓存文件魔数 (8 字节)
pub const CACHE_MAGIC: [u8; 8] = *b"KARTECA\0";
/// 当前二进制缓存格式版本号（格式变更时递增以安全失效旧缓存）
pub const CACHE_FORMAT_VERSION: u32 = 2;
/// 固定二进制头部长度 (magic:8 + version:4 + flags:4 + version_tag_hash:8 + fingerprint:8 + checksum:8 = 40 bytes)
const CACHE_HEADER_LEN: usize = 40;
/// 保留标志位（当前无压缩，未来可扩展）
const CACHE_FLAGS_RAW: u32 = 0;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 确定性 64 位 FNV-1a 哈希（跨工具链版本稳定，用于缓存校验与版本签名）
pub(crate) fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

#[derive(Debug)]
pub struct CompilationCache {
    root: PathBuf,
    enabled: bool,
    version_tag: String,
}

impl CompilationCache {
    pub fn new() -> Self {
        Self::new_with_root(PathBuf::from("target/.karte-cache"))
    }

    pub fn new_with_root(root: PathBuf) -> Self {
        let _ = fs::create_dir_all(&root);
        let enabled = true;
        Self {
            root,
            enabled,
            version_tag: format!(
                "{}-{}",
                env!("CARGO_PKG_VERSION"),
                option_env!("KARTE_CACHE_TAG").unwrap_or("default")
            ),
        }
    }

    /// 覆盖缓存版本标签（用于隔离不同编译器构建或测试版本不匹配回退）
    pub fn with_version_tag(mut self, tag: impl Into<String>) -> Self {
        self.version_tag = tag.into();
        self
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn eligible_filename(&self, filename: &str) -> bool {
        filename != "input" && Path::new(filename).exists()
    }

    /// 返回指定 key 对应的磁盘缓存文件路径
    pub fn cache_path(&self, key: &str) -> PathBuf {
        self.root.join(format!("{key}.cache"))
    }

    pub fn make_key(
        &self,
        filename: &str,
        source_fingerprint: u64,
        interface_hash: u64,
        module_id: Option<&str>,
        optimization_level: OptimizationLevel,
    ) -> String {
        let mut hasher = DefaultHasher::new();
        self.version_tag.hash(&mut hasher);
        filename.hash(&mut hasher);
        source_fingerprint.hash(&mut hasher);
        interface_hash.hash(&mut hasher);
        if let Some(id) = module_id {
            id.hash(&mut hasher);
        }
        format!("{:?}", optimization_level).hash(&mut hasher);
        format!("{:016x}", hasher.finish())
    }

    /// 加载缓存条目（向后兼容接口，使用 key 的确定性指纹校验）
    pub fn load(&self, key: &str) -> Option<(MirProgram, LirProgram)> {
        self.load_with_fingerprint(key, fnv1a_64(key.as_bytes()))
    }

    /// 带显式源码/接口指纹校验加载二进制缓存条目
    ///
    /// 任何魔数不匹配、格式版本不匹配、编译器版本标签不匹配、指纹不匹配、
    /// 校验和不匹配、截断或解析失败均会安全返回 `None` 并自动删除损坏/过期缓存文件。
    pub fn load_with_fingerprint(
        &self,
        key: &str,
        expected_fingerprint: u64,
    ) -> Option<(MirProgram, LirProgram)> {
        if !self.enabled {
            return None;
        }
        let path = self.cache_path(key);
        let bytes = fs::read(&path).ok()?;
        match self.decode_entry(&bytes, expected_fingerprint) {
            Some(programs) => Some(programs),
            None => {
                self.invalidate(key);
                None
            }
        }
    }

    /// 写入缓存条目（向后兼容接口）
    pub fn store(&self, key: &str, mir: &MirProgram, lir: &LirProgram) {
        self.store_with_fingerprint(key, fnv1a_64(key.as_bytes()), mir, lir);
    }

    /// 带显式指纹将 `(MirProgram, LirProgram)` 原子写入带版本头与校验和的二进制缓存文件
    pub fn store_with_fingerprint(
        &self,
        key: &str,
        fingerprint: u64,
        mir: &MirProgram,
        lir: &LirProgram,
    ) {
        if !self.enabled {
            return;
        }
        let _ = fs::create_dir_all(&self.root);
        let encoded = match self.encode_entry(fingerprint, mir, lir) {
            Some(buf) => buf,
            None => return,
        };

        let target_path = self.cache_path(key);
        let tmp_id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self
            .root
            .join(format!("{key}.cache.tmp.{}.{}", std::process::id(), tmp_id));

        let write_ok = File::create(&tmp_path)
            .and_then(|mut file| {
                file.write_all(&encoded)?;
                file.flush()
            })
            .is_ok();

        if write_ok {
            if fs::rename(&tmp_path, &target_path).is_err() {
                let _ = fs::remove_file(&tmp_path);
            }
        } else {
            let _ = fs::remove_file(&tmp_path);
        }
    }

    fn encode_entry(
        &self,
        fingerprint: u64,
        mir: &MirProgram,
        lir: &LirProgram,
    ) -> Option<Vec<u8>> {
        let mir_str = mir.to_ir_string();
        let lir_str = lir.to_ir_string();
        let mir_bytes = mir_str.as_bytes();
        let lir_bytes = lir_str.as_bytes();
        let mir_len = u32::try_from(mir_bytes.len()).ok()?;
        let lir_len = u32::try_from(lir_bytes.len()).ok()?;

        let payload_len = 4 + mir_bytes.len() + 4 + lir_bytes.len();
        let mut payload = Vec::with_capacity(payload_len);
        payload.extend_from_slice(&mir_len.to_le_bytes());
        payload.extend_from_slice(mir_bytes);
        payload.extend_from_slice(&lir_len.to_le_bytes());
        payload.extend_from_slice(lir_bytes);

        let checksum = fnv1a_64(&payload);
        let version_tag_hash = fnv1a_64(self.version_tag.as_bytes());

        let mut out = Vec::with_capacity(CACHE_HEADER_LEN + payload.len());
        out.extend_from_slice(&CACHE_MAGIC);
        out.extend_from_slice(&CACHE_FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&CACHE_FLAGS_RAW.to_le_bytes());
        out.extend_from_slice(&version_tag_hash.to_le_bytes());
        out.extend_from_slice(&fingerprint.to_le_bytes());
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(&payload);
        Some(out)
    }

    fn decode_entry(
        &self,
        bytes: &[u8],
        expected_fingerprint: u64,
    ) -> Option<(MirProgram, LirProgram)> {
        if bytes.len() < CACHE_HEADER_LEN {
            return None;
        }
        if bytes[0..8] != CACHE_MAGIC {
            return None;
        }
        let format_version = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
        if format_version != CACHE_FORMAT_VERSION {
            return None;
        }
        let flags = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
        if flags != CACHE_FLAGS_RAW {
            return None;
        }
        let stored_tag_hash = u64::from_le_bytes(bytes[16..24].try_into().ok()?);
        if stored_tag_hash != fnv1a_64(self.version_tag.as_bytes()) {
            return None;
        }
        let stored_fingerprint = u64::from_le_bytes(bytes[24..32].try_into().ok()?);
        if stored_fingerprint != expected_fingerprint {
            return None;
        }
        let stored_checksum = u64::from_le_bytes(bytes[32..40].try_into().ok()?);

        let payload = &bytes[CACHE_HEADER_LEN..];
        if fnv1a_64(payload) != stored_checksum {
            return None;
        }

        // 解析长度前缀的 MIR / LIR 段
        if payload.len() < 4 {
            return None;
        }
        let mir_len = u32::from_le_bytes(payload[0..4].try_into().ok()?) as usize;
        let mir_end = 4usize.checked_add(mir_len)?;
        if mir_end + 4 > payload.len() {
            return None;
        }
        let mir_text = std::str::from_utf8(&payload[4..mir_end]).ok()?;

        let lir_len = u32::from_le_bytes(payload[mir_end..mir_end + 4].try_into().ok()?) as usize;
        let lir_start = mir_end + 4;
        let lir_end = lir_start.checked_add(lir_len)?;
        if lir_end != payload.len() {
            return None;
        }
        let lir_text = std::str::from_utf8(&payload[lir_start..lir_end]).ok()?;

        let mir = MirProgram::parse_ir(mir_text).ok()?;
        let lir = LirProgram::parse_ir(lir_text).ok()?;
        Some((mir, lir))
    }

    fn invalidate(&self, key: &str) {
        let path = self.cache_path(key);
        let _ = fs::remove_file(path);
    }

    pub fn get(&self, key: &CacheKey) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let path = self.root.join(format!("{}.lir", key.as_str()));
        fs::read_to_string(path).ok()
    }

    pub fn put(&self, key: CacheKey, content: String) {
        if !self.enabled {
            return;
        }
        let path = self.root.join(format!("{}.lir", key.as_str()));
        let _ = fs::write(path, content);
    }
}

impl Default for CompilationCache {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey(String);

impl CacheKey {
    pub fn new(module_id: &str, source_fingerprint: u64) -> Self {
        let mut hasher = DefaultHasher::new();
        module_id.hash(&mut hasher);
        source_fingerprint.hash(&mut hasher);
        Self(format!("{:016x}", hasher.finish()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use karte_diagnostics::Span;
    use karte_lir::{Instruction, LabelId, LirFunction, Operand, Register};
    use karte_mir::{BasicBlockId, MirFunction, Statement, Terminator, Value};

    fn temp_cache_dir(suffix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "karte_cache_test_{}_{}_{}",
            suffix,
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_programs() -> (MirProgram, LirProgram) {
        let mut mir = MirProgram::new();
        let mut mf = MirFunction::new("main".to_string(), vec![]);
        let bb0 = BasicBlockId(0);
        let block = mf.get_block_mut(bb0).unwrap();
        block.add_statement(Statement::Assign {
            target: Value::Temp {
                id: karte_mir::TempId(0),
                ty: None,
            },
            source: Value::Number { value: 42, ty: None },
            span: Span::dummy(),
        });
        block.set_terminator(Terminator::Return {
            value: Some(Value::Temp {
                id: karte_mir::TempId(0),
                ty: None,
            }),
            span: Span::dummy(),
        });
        mir.add_function(mf);
        mir.set_main("main".to_string());

        let mut lir = LirProgram::new();
        let mut lf = LirFunction::new("main".to_string());
        lf.instructions = vec![
            Instruction::Label {
                id: LabelId(1),
                span: Span::dummy(),
            },
            Instruction::Move {
                dst: Register::Virtual(1),
                src: Operand::Immediate { value: 42 },
                span: Span::dummy(),
            },
            Instruction::Return {
                value: Some(Register::Virtual(1)),
                span: Span::dummy(),
            },
        ];
        lir.add_function(lf);
        lir.set_main("main".to_string());

        (mir, lir)
    }

    #[test]
    fn test_cache_binary_hit_and_roundtrip() {
        let dir = temp_cache_dir("hit");
        let cache = CompilationCache::new_with_root(dir.clone());
        let (mir, lir) = sample_programs();

        cache.store_with_fingerprint("mod_main", 0x1234_5678_9abc_def0, &mir, &lir);

        // 验证磁盘文件使用二进制魔数与版本号头部
        let raw = fs::read(cache.cache_path("mod_main")).unwrap();
        assert_eq!(&raw[0..8], &CACHE_MAGIC);
        assert_eq!(
            u32::from_le_bytes(raw[8..12].try_into().unwrap()),
            CACHE_FORMAT_VERSION
        );

        let loaded = cache.load_with_fingerprint("mod_main", 0x1234_5678_9abc_def0);
        assert!(loaded.is_some(), "expected cache hit");
        let (loaded_mir, loaded_lir) = loaded.unwrap();
        assert_eq!(loaded_mir.functions.len(), mir.functions.len());
        assert_eq!(loaded_lir.functions.len(), lir.functions.len());
        assert_eq!(loaded_lir.main_function, lir.main_function);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cache_fingerprint_invalidation() {
        let dir = temp_cache_dir("fp");
        let cache = CompilationCache::new_with_root(dir.clone());
        let (mir, lir) = sample_programs();

        cache.store_with_fingerprint("mod_fp", 0xAAAA_BBBB, &mir, &lir);
        assert!(cache.cache_path("mod_fp").exists());

        // 不同指纹必须 miss 并清理过期文件
        assert!(cache.load_with_fingerprint("mod_fp", 0xCCCC_DDDD).is_none());
        assert!(
            !cache.cache_path("mod_fp").exists(),
            "stale cache entry should be removed on fingerprint mismatch"
        );

        // 也验证 make_key 在源码指纹变化时产生不同 key
        let k1 = cache.make_key("a.karte", 111, 222, Some("mod_a"), OptimizationLevel::Balanced);
        let k2 = cache.make_key("a.karte", 112, 222, Some("mod_a"), OptimizationLevel::Balanced);
        assert_ne!(k1, k2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cache_version_mismatch_fallback() {
        let dir = temp_cache_dir("ver");
        let cache_v1 = CompilationCache::new_with_root(dir.clone()).with_version_tag("0.1.0-old");
        let cache_v2 = CompilationCache::new_with_root(dir.clone()).with_version_tag("0.1.0-new");
        let (mir, lir) = sample_programs();

        // 1. 编译器 version_tag 变更 -> 安全 miss
        cache_v1.store("mod_ver", &mir, &lir);
        assert!(cache_v2.load("mod_ver").is_none());
        assert!(!cache_v2.cache_path("mod_ver").exists());

        // 2. 二进制 format_version 字段篡改（模拟旧格式版本） -> 安全 miss
        cache_v2.store("mod_fmt", &mir, &lir);
        let path = cache_v2.cache_path("mod_fmt");
        let mut raw = fs::read(&path).unwrap();
        raw[8..12].copy_from_slice(&(CACHE_FORMAT_VERSION - 1).to_le_bytes());
        fs::write(&path, &raw).unwrap();
        assert!(cache_v2.load("mod_fmt").is_none());
        assert!(!path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_cache_corrupted_and_truncated_graceful_miss() {
        let dir = temp_cache_dir("corrupt");
        let cache = CompilationCache::new_with_root(dir.clone());
        let (mir, lir) = sample_programs();

        // 1. 单比特翻转（payload 损坏）-> 校验和捕获并安全 miss
        cache.store("mod_flip", &mir, &lir);
        let flip_path = cache.cache_path("mod_flip");
        let mut raw = fs::read(&flip_path).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xFF;
        fs::write(&flip_path, &raw).unwrap();
        assert!(cache.load("mod_flip").is_none());
        assert!(!flip_path.exists());

        // 2. 文件截断 -> 安全 miss
        cache.store("mod_trunc", &mir, &lir);
        let trunc_path = cache.cache_path("mod_trunc");
        let raw = fs::read(&trunc_path).unwrap();
        fs::write(&trunc_path, &raw[..16]).unwrap();
        assert!(cache.load("mod_trunc").is_none());
        assert!(!trunc_path.exists());

        // 3. 旧纯文本格式残留 -> 魔数不匹配安全 miss
        let legacy_path = cache.cache_path("mod_legacy");
        fs::write(&legacy_path, "fn main() {}\n===LIR===\nfn main() {}").unwrap();
        assert!(cache.load("mod_legacy").is_none());
        assert!(!legacy_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
