use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};
use truongphoto_core::{AiTier, ChatTier, HardwareInfo};

const GIB: u64 = 1024 * 1024 * 1024;

/// Maps total system RAM bytes to recommended `(vision_tier, chat_tier)`.
///
/// Vision:
/// - `< 16 GiB` -> `Tier1`, `16 GiB .. < 32 GiB` -> `Tier2`, `>= 32 GiB` -> `Tier3`
///
/// Chat:
/// - `< 16 GiB` -> `Tier1` (Gemma 4 E2B)
/// - `16 GiB .. < 28 GiB` -> `Tier2` (Gemma 4 E4B)
/// - `28 GiB .. < 48 GiB` -> `Tier2Plus` (Gemma 4 12B, ~7 GB). The lower bound sits below 32 so
///   "32 GB" PCs, which report ~31 GiB usable, still qualify. The 15 GB Tier 3 GGUF would
///   swap/OOM on these machines, which often have only 8–12 GB of discrete VRAM.
/// - `>= 48 GiB` -> `Tier3` (Gemma 4 26B-A4B)
pub const fn recommend_tiers_for_ram(total_ram_bytes: u64) -> (AiTier, ChatTier) {
    let vision = if total_ram_bytes < 16 * GIB {
        AiTier::Tier1
    } else if total_ram_bytes < 32 * GIB {
        AiTier::Tier2
    } else {
        AiTier::Tier3
    };
    let chat = if total_ram_bytes < 16 * GIB {
        ChatTier::Tier1
    } else if total_ram_bytes < 28 * GIB {
        ChatTier::Tier2
    } else if total_ram_bytes < 48 * GIB {
        ChatTier::Tier2Plus
    } else {
        ChatTier::Tier3
    };
    (vision, chat)
}

/// Detects host RAM and CPU core count via `sysinfo` and computes recommended AI tiers.
pub fn detect_hardware_info() -> HardwareInfo {
    let sys = System::new_with_specifics(
        RefreshKind::nothing()
            .with_memory(MemoryRefreshKind::everything())
            .with_cpu(CpuRefreshKind::nothing()),
    );

    let total_ram_bytes = sys.total_memory();
    let cpu_cores = {
        let detected = sys.cpus().len();
        if detected > 0 {
            detected
        } else {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        }
    };

    let (recommended_vision_tier, recommended_chat_tier) = recommend_tiers_for_ram(total_ram_bytes);

    HardwareInfo {
        total_ram_bytes,
        cpu_cores,
        recommended_vision_tier,
        recommended_chat_tier,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recommend_tiers_matches_ram_thresholds() {
        assert_eq!(
            recommend_tiers_for_ram(8 * GIB),
            (AiTier::Tier1, ChatTier::Tier1)
        );
        assert_eq!(
            recommend_tiers_for_ram(16 * GIB - 1),
            (AiTier::Tier1, ChatTier::Tier1)
        );
        assert_eq!(
            recommend_tiers_for_ram(16 * GIB),
            (AiTier::Tier2, ChatTier::Tier2)
        );
        assert_eq!(
            recommend_tiers_for_ram(24 * GIB),
            (AiTier::Tier2, ChatTier::Tier2)
        );
        // A "32 GB" Windows PC reports ~31.x GiB usable: steer it to Gemma 4 12B, not 26B.
        assert_eq!(
            recommend_tiers_for_ram(31 * GIB + GIB / 2),
            (AiTier::Tier2, ChatTier::Tier2Plus)
        );
        assert_eq!(
            recommend_tiers_for_ram(32 * GIB),
            (AiTier::Tier3, ChatTier::Tier2Plus)
        );
        assert_eq!(
            recommend_tiers_for_ram(48 * GIB),
            (AiTier::Tier3, ChatTier::Tier3)
        );
        assert_eq!(
            recommend_tiers_for_ram(64 * GIB),
            (AiTier::Tier3, ChatTier::Tier3)
        );
    }

    #[test]
    fn detect_hardware_info_returns_nonzero_cpu_and_ram() {
        let info = detect_hardware_info();
        assert!(info.total_ram_bytes > 0);
        assert!(info.cpu_cores >= 1);
    }
}
