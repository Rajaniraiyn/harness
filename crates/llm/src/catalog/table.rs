//! Written by `mise run models` from <https://models.dev/api.json>.
//!
//! `server/id`, or `/id` for all other servers; tokens; what a million input,
//! cached, written and output tokens cost, in thousandths of a dollar.

#[rustfmt::skip]
pub(super) static NUMBERS: [u32; 129] = [
    128_000, 1_000_000, 131_072, 1_048_576, 272_000, 65_536, 262_144, 922_000, 1_050_000, 10_000, 5_000, 200,
    2_000, 2_500, 32_768, 400_000, 4_000, 500, 100, 600, 30_000, 200_000, 1_250, 16_384,
    1_000, 300, 400, 0, 202_752, 500_000, 1_200, 20_000, 60_000, 12_500, 256_000, 524_288,
    1_400, 6_250, 8_000, 15_000, 204_800, 384_000, 40_000, 64_000, 262_000, 150, 250, 800,
    25_000, 50_000, 98_304, 30, 50, 16_000, 393_216, 1_047_576, 10, 20, 75, 110,
    125, 260, 370, 750, 950, 1_750, 4_400, 8_192, 12_000, 45_000, 209_715, 60,
    375, 1_600, 2_200, 2_400, 3_000, 6_000, 21_000, 75_000, 100_000, 983_040, 991_000, 70,
    175, 240, 1_800, 1_900, 7_500, 14_000, 40_960, 65_535, 131_000, 180_000, 196_608, 270_000,
    943_718, 991_808, 1_024_000, 15, 40, 120, 160, 190, 380, 625, 900, 1_100,
    3_100, 3_200, 3_750, 4_096, 4_500, 6_200, 15_625, 18_000, 22_500, 32_000, 32_766, 67_072,
    104_857, 163_840, 168_000, 192_000, 204_000, 250_000, 450_000, 512_000, 1_048_568,
];

#[rustfmt::skip]
pub(super) static MODELS: [u8; 4403] = [
    // /beam-1-0-501b-a23b: window 1048576 output 131072 efforts ["low", "medium", "high", "xhigh", "max"] no images
    0, 18, 98, 101, 97, 109, 45, 49, 45, 48, 45, 53, 48, 49, 98, 45, 97, 50, 51, 98, 16, 252, 4, 0, 3,
    // /claude-fable-5: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    0, 14, 99, 108, 97, 117, 100, 101, 45, 102, 97, 98, 108, 101, 45, 53, 32, 252, 2, 0, 1,
    // anthropic/claude-fable-5: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 10000/1000/12500/50000
    14, 0, 161, 252, 2, 0, 1, 10, 25, 34, 50,
    // /claude-fable-5-1: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    14, 2, 45, 49, 32, 252, 2, 0, 1,
    // anthropic/claude-fable-5-1: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 10000/250/12500/50000
    16, 0, 161, 252, 2, 0, 1, 10, 47, 34, 50,
    // /claude-fable-5-2: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    15, 1, 50, 32, 252, 2, 0, 1,
    // anthropic/claude-fable-5-2: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 8000/200/10000/40000
    16, 0, 161, 252, 2, 0, 1, 39, 12, 10, 43,
    // /claude-haiku-4-5: window 200000 output 64000 efforts [] images
    7, 9, 104, 97, 105, 107, 117, 45, 52, 45, 53, 32, 128, 22, 0, 44,
    // anthropic/claude-haiku-4-5: window 200000 output 64000 efforts [] images costs 1000/100/1250/5000
    16, 0, 161, 128, 22, 0, 44, 25, 19, 23, 11,
    // /claude-haiku-5-5: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    13, 3, 53, 45, 53, 32, 252, 2, 0, 1,
    // anthropic/claude-haiku-5-5: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 100/10/125/500, over 100000 costs 500/50/625/2500
    16, 0, 225, 252, 2, 0, 1, 19, 57, 61, 18, 18, 53, 106, 14, 81,
    // anthropic/claude-mythos-5: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 10000/1000/12500/50000
    7, 8, 109, 121, 116, 104, 111, 115, 45, 53, 161, 252, 2, 0, 1, 10, 25, 34, 50,
    // anthropic/claude-mythos-5-1: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 10000/250/12500/50000
    15, 2, 45, 49, 161, 252, 2, 0, 1, 10, 47, 34, 50,
    // anthropic/claude-mythos-5-2: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 8000/200/10000/40000
    16, 1, 50, 161, 252, 2, 0, 1, 39, 12, 10, 43,
    // /claude-opus-4-1: window 200000 output 32000 efforts [] images
    7, 8, 111, 112, 117, 115, 45, 52, 45, 49, 32, 128, 22, 0, 118,
    // /claude-opus-4-5: window 200000 output 64000 efforts ["low", "medium", "high"] images
    14, 1, 53, 32, 156, 22, 0, 44,
    // anthropic/claude-opus-4-5: window 200000 output 64000 efforts [] images costs 5000/500/6250/25000
    15, 0, 161, 128, 22, 0, 44, 11, 18, 38, 49,
    // /claude-opus-4-6: window 1000000 output 128000 efforts ["low", "medium", "high", "max"] images
    14, 1, 54, 32, 220, 2, 0, 1,
    // anthropic/claude-opus-4-6: window 1000000 output 128000 efforts ["low", "medium", "high", "max"] images costs 5000/500/6250/25000
    15, 0, 161, 220, 2, 0, 1, 11, 18, 38, 49,
    // /claude-opus-4-7: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    14, 1, 55, 32, 252, 2, 0, 1,
    // anthropic/claude-opus-4-7: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 5000/500/6250/25000
    15, 0, 161, 252, 2, 0, 1, 11, 18, 38, 49,
    // /claude-opus-4-8: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    14, 1, 56, 32, 252, 2, 0, 1,
    // anthropic/claude-opus-4-8: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 5000/500/6250/25000
    15, 0, 161, 252, 2, 0, 1, 11, 18, 38, 49,
    // /claude-opus-5: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    12, 1, 53, 32, 252, 2, 0, 1,
    // anthropic/claude-opus-5: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 5000/500/6250/25000
    13, 0, 161, 252, 2, 0, 1, 11, 18, 38, 49,
    // /claude-opus-5-5: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    13, 2, 45, 53, 32, 252, 2, 0, 1,
    // anthropic/claude-opus-5-5: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 4000/200/5000/20000
    15, 0, 161, 252, 2, 0, 1, 17, 12, 11, 32,
    // /claude-opus-5-6: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    14, 1, 54, 32, 252, 2, 0, 1,
    // anthropic/claude-opus-5-6: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 4000/200/5000/20000
    15, 0, 161, 252, 2, 0, 1, 17, 12, 11, 32,
    // /claude-sonnet-4-5: window 200000 output 64000 efforts [] images
    7, 10, 115, 111, 110, 110, 101, 116, 45, 52, 45, 53, 32, 128, 22, 0, 44,
    // /claude-sonnet-4-6: window 1000000 output 128000 efforts ["low", "medium", "high", "max"] images
    16, 1, 54, 32, 220, 2, 0, 1,
    // anthropic/claude-sonnet-4-6: window 1000000 output 128000 efforts ["low", "medium", "high", "max"] images costs 3000/300/3750/15000
    17, 0, 161, 220, 2, 0, 1, 77, 26, 111, 40,
    // /claude-sonnet-5: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    14, 1, 53, 32, 252, 2, 0, 1,
    // anthropic/claude-sonnet-5: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 2000/200/2500/10000
    15, 0, 161, 252, 2, 0, 1, 13, 12, 14, 10,
    // /claude-sonnet-5-5: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    15, 2, 45, 53, 32, 252, 2, 0, 1,
    // anthropic/claude-sonnet-5-5: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 2000/100/2500/10000
    17, 0, 161, 252, 2, 0, 1, 13, 19, 14, 10,
    // /claude-sonnet-5-6: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    16, 1, 54, 32, 252, 2, 0, 1,
    // anthropic/claude-sonnet-5-6: window 1000000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 2000/100/2500/10000
    17, 0, 161, 252, 2, 0, 1, 13, 19, 14, 10,
    // /deepseek-flash: window 1000000 output 384000 efforts ["low", "high", "max"] images
    0, 14, 100, 101, 101, 112, 115, 101, 101, 107, 45, 102, 108, 97, 115, 104, 32, 212, 2, 0, 42,
    // deepseek/deepseek-flash: window 1048576 output 393216 efforts ["low", "high", "max"] images
    14, 0, 36, 212, 4, 0, 55,
    // minimax/deepseek-flash: window 1000000 output 393216 efforts ["low", "high", "max"] images
    14, 0, 37, 212, 2, 0, 55,
    // /deepseek-r1-0528: window 163840 output 32768 efforts [] no images
    9, 7, 114, 49, 45, 48, 53, 50, 56, 16, 128, 122, 0, 15,
    // /deepseek-v3: window 131072 output 8192 efforts [] no images
    9, 2, 118, 51, 16, 128, 3, 0, 68,
    // /deepseek-v3-1: window 128000 output 8192 efforts [] no images
    11, 2, 45, 49, 16, 128, 1, 0, 68,
    // /deepseek-v3-2: window 128000 output 32768 efforts [] no images
    12, 1, 50, 16, 128, 1, 0, 15,
    // /deepseek-v4-1-flash: window 1000000 output 384000 efforts ["low", "high", "max"] images
    10, 9, 52, 45, 49, 45, 102, 108, 97, 115, 104, 32, 212, 2, 0, 42,
    // /deepseek-v4-1-flash-1017: window 1000000 output 384000 efforts ["none", "low", "high", "max"] images
    19, 5, 45, 49, 48, 49, 55, 32, 213, 2, 0, 42,
    // /deepseek-v4-1-flash-1017-fast: window 1048576 output 262144 efforts ["none", "low", "high", "max"] images
    24, 5, 45, 102, 97, 115, 116, 32, 213, 4, 0, 7,
    // /deepseek-v4-1-flash-1214: window 1000000 output 384000 efforts ["none", "low", "high", "max"] images
    21, 3, 50, 49, 52, 32, 213, 2, 0, 42,
    // /deepseek-v4-1-flash-fast: window 1000000 output 65536 efforts ["none", "low", "high", "max"] images
    20, 4, 102, 97, 115, 116, 32, 213, 2, 0, 6,
    // /deepseek-v4-flash: window 1000000 output 384000 efforts ["low", "high", "max"] no images
    12, 5, 102, 108, 97, 115, 104, 16, 212, 2, 0, 42,
    // deepseek/deepseek-v4-flash: window 1048576 output 393216 efforts ["low", "high", "max"] images
    17, 0, 36, 212, 4, 0, 55,
    // /deepseek-v4-flash-0731: window 1000000 output 384000 efforts ["none", "low", "high", "max"] no images
    17, 5, 45, 48, 55, 51, 49, 16, 213, 2, 0, 42,
    // /deepseek-v4-flash-vision-exp: window 1000000 output 262144 efforts ["none", "low", "high", "max"] images
    18, 10, 118, 105, 115, 105, 111, 110, 45, 101, 120, 112, 32, 213, 2, 0, 7,
    // deepseek/deepseek-v4-flash-vision-exp: window 1048576 output 393216 efforts ["low", "high", "max"] images
    28, 0, 36, 212, 4, 0, 55,
    // /deepseek-v4-pro: window 1000000 output 384000 efforts ["low", "high", "max"] no images
    12, 3, 112, 114, 111, 16, 212, 2, 0, 42,
    // deepseek/deepseek-v4-pro: window 1048576 output 393216 efforts ["low", "high", "max"] no images
    15, 0, 20, 212, 4, 0, 55,
    // /deepseek-v4-pro-0813: window 1000000 output 384000 efforts ["low", "high", "max"] no images
    15, 5, 45, 48, 56, 49, 51, 16, 212, 2, 0, 42,
    // /ember-1: window 1048576 output 131072 efforts ["none", "low", "high", "max"] images
    0, 7, 101, 109, 98, 101, 114, 45, 49, 32, 213, 4, 0, 3,
    // /ergo-1-0: window 1048568 output 131072 efforts ["low", "medium", "high", "max"] no images
    1, 7, 114, 103, 111, 45, 49, 45, 48, 16, 220, 128, 129, 0, 3,
    // /fugu-max: window 1000000 output 128000 efforts ["high", "xhigh", "max"] images
    0, 8, 102, 117, 103, 117, 45, 109, 97, 120, 32, 240, 2, 0, 1,
    // /fugu-ultra: window 1000000 output 128000 efforts ["high", "xhigh", "max"] images
    5, 5, 117, 108, 116, 114, 97, 32, 240, 2, 0, 1,
    // /gemini-2-5-flash: window 1048576 output 65535 efforts [] images
    0, 16, 103, 101, 109, 105, 110, 105, 45, 50, 45, 53, 45, 102, 108, 97, 115, 104, 32, 128, 4, 0, 92,
    // /gemini-2-5-flash-lite: window 1048576 output 65535 efforts [] images
    16, 5, 45, 108, 105, 116, 101, 32, 128, 4, 0, 92,
    // /gemini-2-5-pro: window 1048576 output 65536 efforts [] images
    11, 3, 112, 114, 111, 32, 128, 4, 0, 6,
    // /gemini-3-1-flash-lite: window 1048576 output 65536 efforts ["minimal", "low", "medium", "high"] images
    7, 14, 51, 45, 49, 45, 102, 108, 97, 115, 104, 45, 108, 105, 116, 101, 32, 158, 4, 0, 6,
    // /gemini-3-1-pro-preview: window 1048576 output 65536 efforts ["low", "medium", "high"] images
    11, 11, 112, 114, 111, 45, 112, 114, 101, 118, 105, 101, 119, 32, 156, 4, 0, 6,
    // /gemini-3-1-pro-preview-customtools: window 1048576 output 65536 efforts ["low", "medium", "high"] images
    22, 12, 45, 99, 117, 115, 116, 111, 109, 116, 111, 111, 108, 115, 32, 156, 4, 0, 6,
    // /gemini-3-5-flash: window 1048576 output 65536 efforts ["minimal", "low", "medium", "high"] images
    9, 7, 53, 45, 102, 108, 97, 115, 104, 32, 158, 4, 0, 6,
    // /gemini-3-5-flash-lite: window 1048576 output 65536 efforts ["minimal", "low", "medium", "high"] images
    16, 5, 45, 108, 105, 116, 101, 32, 158, 4, 0, 6,
    // /gemini-3-6-flash: window 1048576 output 65536 efforts ["minimal", "low", "medium", "high"] images
    9, 7, 54, 45, 102, 108, 97, 115, 104, 32, 158, 4, 0, 6,
    // /gemini-3-7-flash: window 1048576 output 65536 efforts ["low", "medium", "high"] images
    9, 7, 55, 45, 102, 108, 97, 115, 104, 32, 156, 4, 0, 6,
    // /gemini-3-8-flash: window 1048576 output 65536 efforts ["low", "medium", "high"] images
    9, 7, 56, 45, 102, 108, 97, 115, 104, 32, 156, 4, 0, 6,
    // /gemini-3-flash-preview: window 1048576 output 65536 efforts ["minimal", "low", "medium", "high"] images
    9, 13, 102, 108, 97, 115, 104, 45, 112, 114, 101, 118, 105, 101, 119, 32, 158, 4, 0, 6,
    // /gemini-4-argon: window 1048576 output 65536 efforts ["low", "medium", "high"] images
    7, 7, 52, 45, 97, 114, 103, 111, 110, 32, 156, 4, 0, 6,
    // /gemini-4-carbon: window 1048576 output 65536 efforts ["low", "medium", "high"] images
    9, 6, 99, 97, 114, 98, 111, 110, 32, 156, 4, 0, 6,
    // /gemini-4-hydrogen: window 1048576 output 65536 efforts ["low", "medium", "high", "xhigh"] images
    9, 8, 104, 121, 100, 114, 111, 103, 101, 110, 32, 188, 4, 0, 6,
    // /gemini-4-neon: window 1048576 output 65536 efforts ["low", "medium", "high", "xhigh"] images
    9, 4, 110, 101, 111, 110, 32, 188, 4, 0, 6,
    // /gemini-helium: window 1048576 output 65536 efforts ["minimal", "low", "medium", "high", "xhigh"] images
    7, 6, 104, 101, 108, 105, 117, 109, 32, 190, 4, 0, 6,
    // /gemma-3-12b-it: window 131072 output 16384 efforts [] images
    3, 11, 109, 97, 45, 51, 45, 49, 50, 98, 45, 105, 116, 32, 128, 3, 0, 24,
    // /gemma-3-27b-it: window 128000 output 16384 efforts [] images
    8, 6, 50, 55, 98, 45, 105, 116, 32, 128, 1, 0, 24,
    // /gemma-4-26b-a4b-it: window 262144 output 32768 efforts [] images
    6, 12, 52, 45, 50, 54, 98, 45, 97, 52, 98, 45, 105, 116, 32, 128, 7, 0, 15,
    // /gemma-4-31b-it: window 262000 output 32768 efforts [] images
    8, 6, 51, 49, 98, 45, 105, 116, 32, 128, 45, 0, 15,
    // zai/glm-4-32b-0414-128k: window 128000 output 16384 efforts [] no images costs 100/100/100/100
    1, 18, 108, 109, 45, 52, 45, 51, 50, 98, 45, 48, 52, 49, 52, 45, 49, 50, 56, 107, 151, 128, 1, 0, 24, 19, 19, 19, 19,
    // /glm-4-5: window 128000 output 98304 efforts [] no images
    6, 1, 53, 16, 128, 1, 0, 51,
    // zai/glm-4-5: window 131072 output 98304 efforts [] no images costs 600/110/600/2200
    7, 0, 151, 128, 3, 0, 51, 20, 60, 20, 75,
    // /glm-4-5-air: window 128000 output 98304 efforts [] no images
    7, 4, 45, 97, 105, 114, 16, 128, 1, 0, 51,
    // zai/glm-4-5-air: window 131072 output 98304 efforts [] no images costs 200/30/200/1100
    11, 0, 151, 128, 3, 0, 51, 12, 52, 12, 108,
    // zai/glm-4-5-flash: window 131072 output 98304 efforts [] no images costs 0/0/0/0
    8, 5, 102, 108, 97, 115, 104, 151, 128, 3, 0, 51, 28, 28, 28, 28,
    // /glm-4-5v: window 65536 output 16000 efforts [] images
    7, 1, 118, 32, 128, 6, 0, 54,
    // zai/glm-4-5v: window 65536 output 16384 efforts [] images costs 600/110/600/1800
    8, 0, 167, 128, 6, 0, 24, 20, 60, 20, 87,
    // /glm-4-6: window 200000 output 131072 efforts [] no images
    6, 1, 54, 16, 128, 22, 0, 3,
    // zai/glm-4-6: window 202752 output 131072 efforts [] no images costs 600/110/600/2200
    7, 0, 151, 128, 29, 0, 3, 20, 60, 20, 75,
    // /glm-4-6v: window 131072 output 32768 efforts [] images
    7, 1, 118, 32, 128, 3, 0, 15,
    // zai/glm-4-6v: window 131072 output 32768 efforts [] images costs 300/50/300/900
    8, 0, 167, 128, 3, 0, 15, 26, 53, 26, 107,
    // zai/glm-4-6v-flash: window 131072 output 32768 efforts [] images costs 0/0/0/0
    8, 6, 45, 102, 108, 97, 115, 104, 167, 128, 3, 0, 15, 28, 28, 28, 28,
    // /glm-4-7: window 202752 output 131072 efforts [] no images
    6, 1, 55, 16, 128, 29, 0, 3,
    // zai/glm-4-7: window 202752 output 131072 efforts [] no images costs 600/110/600/2200
    7, 0, 151, 128, 29, 0, 3, 20, 60, 20, 75,
    // /glm-4-7-flash: window 131072 output 128000 efforts [] no images
    7, 6, 45, 102, 108, 97, 115, 104, 16, 128, 3, 0, 1,
    // zai/glm-4-7-flash: window 202752 output 131072 efforts [] no images costs 0/0/0/0
    13, 0, 151, 128, 29, 0, 3, 28, 28, 28, 28,
    // /glm-4-7-flashx: window 200000 output 128000 efforts [] no images
    13, 1, 120, 16, 128, 22, 0, 1,
    // zai/glm-4-7-flashx: window 202752 output 131072 efforts [] no images costs 70/10/70/400
    14, 0, 151, 128, 29, 0, 3, 84, 57, 84, 27,
    // /glm-5: window 202752 output 128000 efforts [] no images
    4, 1, 53, 16, 128, 29, 0, 1,
    // zai/glm-5: window 202752 output 131072 efforts [] no images costs 1000/200/1000/3200
    5, 0, 151, 128, 29, 0, 3, 25, 12, 25, 110,
    // /glm-5-1: window 202752 output 128000 efforts [] no images
    5, 2, 45, 49, 16, 128, 29, 0, 1,
    // zai/glm-5-1: window 202752 output 131072 efforts [] no images costs 1400/260/1400/4400
    7, 0, 151, 128, 29, 0, 3, 37, 62, 37, 67,
    // /glm-5-2: window 1000000 output 131072 efforts ["high", "max"] no images
    6, 1, 50, 16, 208, 2, 0, 3,
    // zai/glm-5-2: window 1000000 output 131072 efforts ["high", "max"] no images costs 1400/260/1400/4400
    7, 0, 151, 208, 2, 0, 3, 37, 62, 37, 67,
    // /glm-5-2-fast: window 1000000 output 131072 efforts ["high"] no images
    7, 5, 45, 102, 97, 115, 116, 16, 144, 2, 0, 3,
    // /glm-5-3: window 1000000 output 131072 efforts ["low", "high", "max"] no images
    6, 1, 51, 16, 212, 2, 0, 3,
    // zai/glm-5-3: window 1000000 output 131072 efforts ["low", "high", "max"] no images costs 1400/260/1400/4400
    7, 0, 151, 212, 2, 0, 3, 37, 62, 37, 67,
    // /glm-5-3-fast: window 1000000 output 131072 efforts ["low", "high", "max"] no images
    7, 5, 45, 102, 97, 115, 116, 16, 212, 2, 0, 3,
    // /glm-5-3-flash: window 1000000 output 131072 efforts ["low", "high", "max"] images
    9, 4, 108, 97, 115, 104, 32, 212, 2, 0, 3,
    // zai/glm-5-3-flash: window 1000000 output 131072 efforts ["low", "high", "max"] images costs 150/30/150/500
    13, 0, 167, 212, 2, 0, 3, 46, 52, 46, 18,
    // /glm-5-3-flashx: window 1000000 output 131072 efforts ["low", "high", "max"] images
    13, 1, 120, 32, 212, 2, 0, 3,
    // zai/glm-5-3-flashx: window 1000000 output 131072 efforts ["low", "high", "max"] images costs 370/75/370/1250
    14, 0, 167, 212, 2, 0, 3, 63, 59, 63, 23,
    // /glm-5-3-flashx-legal: window 1000000 output 131072 efforts ["low", "high", "max"] images
    14, 6, 45, 108, 101, 103, 97, 108, 32, 212, 2, 0, 3,
    // zai/glm-5-3-flashx-legal: window 1000000 output 131072 efforts ["low", "high", "max"] images costs 370/75/370/1250
    20, 0, 167, 212, 2, 0, 3, 63, 59, 63, 23,
    // /glm-5-4: window 1000000 output 131072 efforts ["low", "high", "max"] images
    6, 1, 52, 32, 212, 2, 0, 3,
    // zai/glm-5-4: window 1000000 output 131072 efforts ["low", "high", "max"] images costs 1400/260/1400/4400
    7, 0, 167, 212, 2, 0, 3, 37, 62, 37, 67,
    // /glm-5-turbo: window 200000 output 131072 efforts [] no images
    6, 5, 116, 117, 114, 98, 111, 16, 128, 22, 0, 3,
    // zai/glm-5-turbo: window 202752 output 131072 efforts [] no images costs 1200/240/1200/4000
    11, 0, 151, 128, 29, 0, 3, 31, 86, 31, 17,
    // /glm-5v-turbo: window 202752 output 131072 efforts [] images
    5, 7, 118, 45, 116, 117, 114, 98, 111, 32, 128, 29, 0, 3,
    // zai/glm-5v-turbo: window 202752 output 131072 efforts [] images costs 1200/240/1200/4000
    12, 0, 167, 128, 29, 0, 3, 31, 86, 31, 17,
    // /gpt-4-1: window 1047576 output 32768 efforts [] images
    1, 6, 112, 116, 45, 52, 45, 49, 32, 128, 56, 0, 15,
    // openai/gpt-4-1: window 1047576 output 32768 efforts [] images costs 2000/500/2000/8000
    7, 0, 162, 128, 56, 0, 15, 13, 18, 13, 39,
    // /gpt-4-1-mini: window 1047576 output 32768 efforts [] images
    7, 5, 45, 109, 105, 110, 105, 32, 128, 56, 0, 15,
    // openai/gpt-4-1-mini: window 1047576 output 32768 efforts [] images costs 400/100/400/1600
    12, 0, 162, 128, 56, 0, 15, 27, 19, 27, 74,
    // /gpt-4-1-nano: window 1047576 output 32768 efforts [] images
    8, 4, 110, 97, 110, 111, 32, 128, 56, 0, 15,
    // /gpt-4o: window 128000 output 16384 efforts [] images
    5, 1, 111, 32, 128, 1, 0, 24,
    // openai/gpt-4o: window 128000 output 16384 efforts [] images costs 2500/1250/2500/10000
    6, 0, 162, 128, 1, 0, 24, 14, 23, 14, 10,
    // /gpt-4o-mini: window 128000 output 16384 efforts [] images
    6, 5, 45, 109, 105, 110, 105, 32, 128, 1, 0, 24,
    // openai/gpt-4o-mini: window 128000 output 16384 efforts [] images costs 150/75/150/600
    11, 0, 162, 128, 1, 0, 24, 46, 59, 46, 20,
    // /gpt-5: window 400000 input 272000 output 128000 efforts ["minimal", "low", "medium", "high"] images
    4, 1, 53, 32, 158, 16, 5, 1,
    // /gpt-5-1: window 400000 input 272000 output 128000 efforts ["none", "low", "medium", "high"] images
    5, 2, 45, 49, 32, 157, 16, 5, 1,
    // openai/gpt-5-1: window 400000 input 272000 output 128000 efforts ["none", "low", "medium", "high"] images costs 1250/125/1250/10000
    7, 0, 162, 157, 16, 5, 1, 23, 61, 23, 10,
    // /gpt-5-1-codex: window 400000 input 272000 output 128000 efforts ["low", "medium", "high"] images
    7, 6, 45, 99, 111, 100, 101, 120, 32, 156, 16, 5, 1,
    // /gpt-5-1-codex-max: window 400000 input 272000 output 128000 efforts ["low", "medium", "high", "xhigh"] images
    13, 4, 45, 109, 97, 120, 32, 188, 16, 5, 1,
    // /gpt-5-1-codex-mini: window 400000 input 272000 output 128000 efforts ["low", "medium", "high"] images
    15, 3, 105, 110, 105, 32, 156, 16, 5, 1,
    // /gpt-5-2: window 400000 input 272000 output 128000 efforts ["none", "low", "medium", "high", "xhigh"] images
    6, 1, 50, 32, 189, 16, 5, 1,
    // openai/gpt-5-2: window 400000 input 272000 output 128000 efforts ["none", "low", "medium", "high", "xhigh"] images costs 1750/175/1750/14000
    7, 0, 162, 189, 16, 5, 1, 66, 85, 66, 90,
    // /gpt-5-2-codex: window 400000 input 272000 output 128000 efforts ["low", "medium", "high", "xhigh"] images
    7, 6, 45, 99, 111, 100, 101, 120, 32, 188, 16, 5, 1,
    // /gpt-5-2-pro: window 400000 input 272000 output 128000 efforts ["medium", "high", "xhigh"] images
    8, 3, 112, 114, 111, 32, 184, 16, 5, 1,
    // openai/gpt-5-2-pro: window 400000 input 272000 output 128000 efforts ["medium", "high", "xhigh"] images costs 21000/21000/21000/168000
    11, 0, 162, 184, 16, 5, 1, 79, 79, 79, 123,
    // /gpt-5-3-codex: window 400000 input 272000 output 128000 efforts ["none", "low", "medium", "high", "xhigh"] images
    6, 7, 51, 45, 99, 111, 100, 101, 120, 32, 189, 16, 5, 1,
    // openai/gpt-5-3-codex: window 400000 input 272000 output 128000 efforts ["none", "low", "medium", "high", "xhigh"] images costs 1750/175/1750/14000
    13, 0, 162, 189, 16, 5, 1, 66, 85, 66, 90,
    // /gpt-5-4: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh"] images
    6, 1, 52, 32, 189, 9, 8, 1,
    // openai/gpt-5-4: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh"] images costs 2500/250/2500/15000, over 272000 costs 5000/500/5000/22500
    7, 0, 226, 189, 9, 8, 1, 14, 47, 14, 40, 11, 18, 11, 117, 5,
    // /gpt-5-4-mini: window 400000 input 272000 output 128000 efforts ["none", "low", "medium", "high", "xhigh"] images
    7, 5, 45, 109, 105, 110, 105, 32, 189, 16, 5, 1,
    // openai/gpt-5-4-mini: window 400000 input 272000 output 128000 efforts ["none", "low", "medium", "high", "xhigh"] images costs 750/75/750/4500
    12, 0, 162, 189, 16, 5, 1, 64, 59, 64, 113,
    // /gpt-5-4-nano: window 400000 input 272000 output 128000 efforts ["none", "low", "medium", "high", "xhigh"] images
    8, 4, 110, 97, 110, 111, 32, 189, 16, 5, 1,
    // openai/gpt-5-4-nano: window 400000 input 272000 output 128000 efforts ["none", "low", "medium", "high", "xhigh"] images costs 200/20/200/1250
    12, 0, 162, 189, 16, 5, 1, 12, 58, 12, 23,
    // /gpt-5-4-pro: window 1050000 input 922000 output 128000 efforts ["medium", "high", "xhigh"] images
    8, 3, 112, 114, 111, 32, 184, 9, 8, 1,
    // openai/gpt-5-4-pro: window 1050000 input 922000 output 128000 efforts ["medium", "high", "xhigh"] images costs 30000/30000/30000/180000, over 272000 costs 60000/60000/60000/270000
    11, 0, 226, 184, 9, 8, 1, 21, 21, 21, 94, 33, 33, 33, 96, 5,
    // /gpt-5-5: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh"] images
    6, 1, 53, 32, 189, 9, 8, 1,
    // openai/gpt-5-5: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh"] images costs 5000/500/5000/30000, over 272000 costs 10000/1000/10000/45000
    7, 0, 226, 189, 9, 8, 1, 11, 18, 11, 21, 10, 25, 10, 70, 5,
    // /gpt-5-5-pro: window 1050000 input 922000 output 128000 efforts ["medium", "high", "xhigh"] images
    7, 4, 45, 112, 114, 111, 32, 184, 9, 8, 1,
    // openai/gpt-5-5-pro: window 1050000 input 922000 output 128000 efforts ["medium", "high", "xhigh"] images costs 30000/30000/30000/180000, over 272000 costs 60000/60000/60000/270000
    11, 0, 226, 184, 9, 8, 1, 21, 21, 21, 94, 33, 33, 33, 96, 5,
    // openai/gpt-5-6: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images costs 5000/500/6250/30000, over 272000 costs 10000/1000/12500/45000
    6, 1, 54, 226, 253, 9, 8, 1, 11, 18, 38, 21, 10, 25, 34, 70, 5,
    // /gpt-5-6-luna: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images
    7, 5, 45, 108, 117, 110, 97, 32, 253, 9, 8, 1,
    // openai/gpt-5-6-luna: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images costs 200/20/250/1200, over 272000 costs 400/40/500/1800
    12, 0, 226, 253, 9, 8, 1, 12, 58, 47, 31, 27, 101, 18, 87, 5,
    // /gpt-5-6-sol: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images
    8, 3, 115, 111, 108, 32, 253, 9, 8, 1,
    // openai/gpt-5-6-sol: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images costs 5000/500/6250/30000, over 272000 costs 10000/1000/12500/45000
    11, 0, 226, 253, 9, 8, 1, 11, 18, 38, 21, 10, 25, 34, 70, 5,
    // /gpt-5-6-terra: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images
    8, 5, 116, 101, 114, 114, 97, 32, 253, 9, 8, 1,
    // openai/gpt-5-6-terra: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images costs 2000/200/2500/12000, over 272000 costs 4000/400/5000/18000
    13, 0, 226, 253, 9, 8, 1, 13, 12, 14, 69, 17, 27, 11, 116, 5,
    // /gpt-5-codex: window 400000 input 272000 output 128000 efforts ["low", "medium", "high"] images
    6, 5, 99, 111, 100, 101, 120, 32, 156, 16, 5, 1,
    // /gpt-5-mini: window 400000 input 272000 output 128000 efforts ["minimal", "low", "medium", "high"] images
    6, 4, 109, 105, 110, 105, 32, 158, 16, 5, 1,
    // /gpt-5-nano: window 400000 input 272000 output 128000 efforts ["minimal", "low", "medium", "high"] images
    6, 4, 110, 97, 110, 111, 32, 158, 16, 5, 1,
    // /gpt-5-pro: window 400000 input 272000 output 128000 efforts ["high"] images
    6, 3, 112, 114, 111, 32, 144, 16, 5, 1,
    // /gpt-6-1-sol: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    4, 7, 54, 45, 49, 45, 115, 111, 108, 32, 252, 9, 8, 1,
    // openai/gpt-6-1-sol: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 2000/100/2500/10000, over 272000 costs 4000/200/5000/15000
    11, 0, 226, 252, 9, 8, 1, 13, 19, 14, 10, 17, 12, 11, 40, 5,
    // openai/gpt-6-1-sol-healthcare: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 2000/100/2000/10000, over 272000 costs 4000/200/4000/15000
    11, 11, 45, 104, 101, 97, 108, 116, 104, 99, 97, 114, 101, 226, 252, 9, 8, 1, 13, 19, 13, 10, 17, 12, 17, 40, 5,
    // /gpt-6-1-terra: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images
    8, 5, 116, 101, 114, 114, 97, 32, 253, 9, 8, 1,
    // openai/gpt-6-1-terra: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images costs 1000/50/1250/5000, over 272000 costs 2000/100/2500/7500
    13, 0, 226, 253, 9, 8, 1, 25, 53, 23, 11, 13, 19, 14, 89, 5,
    // openai/gpt-6-1-terra-healthcare: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images costs 1000/50/1250/5000, over 272000 costs 2000/100/2500/7500
    13, 11, 45, 104, 101, 97, 108, 116, 104, 99, 97, 114, 101, 226, 253, 9, 8, 1, 25, 53, 23, 11, 13, 19, 14, 89, 5,
    // /gpt-6-2-astra: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    6, 7, 50, 45, 97, 115, 116, 114, 97, 32, 252, 9, 8, 1,
    // openai/gpt-6-2-astra: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 8000/400/10000/40000, over 272000 costs 16000/800/20000/60000
    13, 0, 226, 252, 9, 8, 1, 39, 27, 10, 43, 54, 48, 32, 33, 5,
    // openai/gpt-6-2-astra-healthcare: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 8000/400/10000/40000, over 272000 costs 16000/800/20000/60000
    13, 11, 45, 104, 101, 97, 108, 116, 104, 99, 97, 114, 101, 226, 252, 9, 8, 1, 39, 27, 10, 43, 54, 48, 32, 33, 5,
    // /gpt-6-2-sol: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    8, 3, 115, 111, 108, 32, 252, 9, 8, 1,
    // openai/gpt-6-2-sol: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 2000/100/2500/10000, over 272000 costs 4000/200/5000/15000
    11, 0, 226, 252, 9, 8, 1, 13, 19, 14, 10, 17, 12, 11, 40, 5,
    // openai/gpt-6-2-sol-healthcare: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 2000/100/2500/10000, over 272000 costs 4000/200/5000/15000
    11, 11, 45, 104, 101, 97, 108, 116, 104, 99, 97, 114, 101, 226, 252, 9, 8, 1, 13, 19, 14, 10, 17, 12, 11, 40, 5,
    // /gpt-6-3-astra: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    6, 7, 51, 45, 97, 115, 116, 114, 97, 32, 252, 9, 8, 1,
    // openai/gpt-6-3-astra: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 8000/400/10000/40000, over 272000 costs 16000/800/20000/60000
    13, 0, 226, 252, 9, 8, 1, 39, 27, 10, 43, 54, 48, 32, 33, 5,
    // openai/gpt-6-3-astra-healthcare: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 8000/400/10000/40000, over 272000 costs 16000/800/20000/60000
    13, 11, 45, 104, 101, 97, 108, 116, 104, 99, 97, 114, 101, 226, 252, 9, 8, 1, 39, 27, 10, 43, 54, 48, 32, 33, 5,
    // /gpt-6-astra: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images
    6, 5, 97, 115, 116, 114, 97, 32, 252, 9, 8, 1,
    // openai/gpt-6-astra: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 10000/1000/12500/50000, over 272000 costs 20000/2000/25000/75000
    11, 0, 226, 252, 9, 8, 1, 10, 25, 34, 50, 32, 13, 49, 80, 5,
    // openai/gpt-6-astra-healthcare: window 1050000 input 922000 output 128000 efforts ["low", "medium", "high", "xhigh", "max"] images costs 10000/1000/10000/50000, over 272000 costs 20000/2000/20000/75000
    11, 11, 45, 104, 101, 97, 108, 116, 104, 99, 97, 114, 101, 226, 252, 9, 8, 1, 10, 25, 10, 50, 32, 13, 32, 80, 5,
    // /gpt-6-luna: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images
    6, 4, 108, 117, 110, 97, 32, 253, 9, 8, 1,
    // openai/gpt-6-luna: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images costs 100/10/125/500, over 272000 costs 200/20/250/750
    10, 0, 226, 253, 9, 8, 1, 19, 57, 61, 18, 12, 58, 47, 64, 5,
    // openai/gpt-6-luna-healthcare: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images costs 100/10/125/500, over 272000 costs 200/20/250/750
    10, 11, 45, 104, 101, 97, 108, 116, 104, 99, 97, 114, 101, 226, 253, 9, 8, 1, 19, 57, 61, 18, 12, 58, 47, 64, 5,
    // /gpt-6-sol: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images
    6, 3, 115, 111, 108, 32, 253, 9, 8, 1,
    // openai/gpt-6-sol: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images costs 2000/200/2500/10000, over 272000 costs 4000/400/5000/15000
    9, 0, 226, 253, 9, 8, 1, 13, 12, 14, 10, 17, 27, 11, 40, 5,
    // openai/gpt-daybreak-blue-latest: window 1050000 input 922000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images costs 5000/500/6250/30000, over 272000 costs 10000/1000/12500/45000
    4, 20, 100, 97, 121, 98, 114, 101, 97, 107, 45, 98, 108, 117, 101, 45, 108, 97, 116, 101, 115, 116, 226, 253, 9, 8, 1, 11, 18, 38, 21, 10, 25, 34, 70, 5,
    // openai/gpt-daybreak-red-latest: window 400000 input 272000 output 128000 efforts ["none", "low", "medium", "high", "xhigh", "max"] images costs 12500/1250/15625/75000
    13, 10, 114, 101, 100, 45, 108, 97, 116, 101, 115, 116, 162, 253, 16, 5, 1, 34, 23, 115, 80,
    // /gpt-oss-120b: window 131072 input 131000 output 65536 efforts ["low", "medium", "high"] no images
    4, 8, 111, 115, 115, 45, 49, 50, 48, 98, 16, 156, 3, 93, 6,
    // /gpt-oss-20b: window 131072 input 131000 output 32766 efforts ["low", "medium", "high"] no images
    8, 3, 50, 48, 98, 16, 156, 3, 93, 119,
    // /gpt-oss-safeguard-20b: window 131072 output 65536 efforts ["low", "medium", "high"] no images
    8, 13, 115, 97, 102, 101, 103, 117, 97, 114, 100, 45, 50, 48, 98, 16, 156, 3, 0, 6,
    // /grok-4-1-fast-reasoning: window 128000 output 30000 efforts [] images
    1, 22, 114, 111, 107, 45, 52, 45, 49, 45, 102, 97, 115, 116, 45, 114, 101, 97, 115, 111, 110, 105, 110, 103, 32, 128, 1, 0, 21,
    // xai/grok-4-20-0309-non-reasoning: window 1000000 output 30000 efforts [] images costs 1250/200/1250/2500, over 200000 costs 2500/400/2500/5000
    7, 21, 50, 48, 45, 48, 51, 48, 57, 45, 110, 111, 110, 45, 114, 101, 97, 115, 111, 110, 105, 110, 103, 227, 128, 2, 0, 21, 23, 12, 23, 14, 14, 27, 14, 11, 22,
    // xai/grok-4-20-0309-reasoning: window 1000000 output 30000 efforts [] images costs 1250/200/1250/2500, over 200000 costs 2500/400/2500/5000
    15, 9, 114, 101, 97, 115, 111, 110, 105, 110, 103, 227, 128, 2, 0, 21, 23, 12, 23, 14, 14, 27, 14, 11, 22,
    // /grok-4-20-non-reasoning: window 1000000 output 30000 efforts [] images
    10, 13, 110, 111, 110, 45, 114, 101, 97, 115, 111, 110, 105, 110, 103, 32, 128, 2, 0, 21,
    // /grok-4-20-reasoning: window 1000000 output 30000 efforts [] images
    10, 9, 114, 101, 97, 115, 111, 110, 105, 110, 103, 32, 128, 2, 0, 21,
    // /grok-4-3: window 1000000 output 30000 efforts ["none", "low", "medium", "high"] images
    7, 1, 51, 32, 157, 2, 0, 21,
    // xai/grok-4-3: window 1000000 output 30000 efforts ["none", "low", "medium", "high", "xhigh"] images costs 1250/200/1250/2500, over 200000 costs 2500/400/2500/5000
    8, 0, 227, 189, 2, 0, 21, 23, 12, 23, 14, 14, 27, 14, 11, 22,
    // /grok-4-5: window 500000 output 500000 efforts ["low", "medium", "high"] images
    7, 1, 53, 32, 156, 30, 0, 30,
    // xai/grok-4-5: window 500000 output 500000 efforts ["low", "medium", "high", "xhigh"] images costs 2000/300/2000/6000, over 200000 costs 4000/600/4000/12000
    8, 0, 227, 188, 30, 0, 30, 13, 26, 13, 78, 17, 20, 17, 69, 22,
    // /grok-4-6: window 500000 output 450000 efforts ["low", "medium", "high", "xhigh"] images
    7, 1, 54, 32, 188, 30, 0, 127,
    // xai/grok-4-6: window 500000 output 500000 efforts ["low", "medium", "high", "xhigh"] images costs 2000/500/2000/6000, over 200000 costs 4000/1000/4000/12000
    8, 0, 227, 188, 30, 0, 30, 13, 18, 13, 78, 17, 25, 17, 69, 22,
    // /grok-4-7: window 500000 output 500000 efforts ["low", "medium", "high", "xhigh"] images
    7, 1, 55, 32, 188, 30, 0, 30,
    // xai/grok-4-7: window 500000 output 500000 efforts ["low", "medium", "high", "xhigh"] images costs 2000/500/2000/6000, over 200000 costs 4000/1000/4000/12000
    8, 0, 227, 188, 30, 0, 30, 13, 18, 13, 78, 17, 25, 17, 69, 22,
    // /hy3: window 256000 input 192000 output 128000 efforts ["none", "low", "high"] no images
    0, 3, 104, 121, 51, 16, 149, 35, 124, 1,
    // /hy4: window 1048576 input 983040 output 65536 efforts ["none", "high"] images
    2, 1, 52, 32, 145, 4, 82, 6,
    // /hy4-flash: window 1048576 input 983040 output 65536 efforts ["none", "high"] images
    3, 6, 45, 102, 108, 97, 115, 104, 32, 145, 4, 82, 6,
    // /hy4-preview: window 1024000 input 983040 output 65536 efforts ["none", "high"] no images
    4, 7, 112, 114, 101, 118, 105, 101, 119, 16, 145, 99, 82, 6,
    // /inkling: window 262144 output 65536 efforts ["none", "minimal", "low", "medium", "high"] images
    0, 7, 105, 110, 107, 108, 105, 110, 103, 32, 159, 7, 0, 6,
    // /inkling-2-mini: window 1048576 output 65536 efforts ["none", "minimal", "low", "medium", "high", "xhigh", "max"] images
    7, 7, 45, 50, 45, 109, 105, 110, 105, 32, 255, 4, 0, 6,
    // /inkling-2-small: window 524288 output 131072 efforts ["none", "minimal", "low", "medium", "high", "max"] images
    10, 5, 115, 109, 97, 108, 108, 32, 223, 36, 0, 3,
    // /inkling-small: window 524288 output 262144 efforts ["none", "minimal", "low", "medium", "high", "max"] images
    8, 5, 115, 109, 97, 108, 108, 32, 223, 36, 0, 7,
    // /kimi-k2-5: window 262144 output 98304 efforts [] images
    0, 9, 107, 105, 109, 105, 45, 107, 50, 45, 53, 32, 128, 7, 0, 51,
    // /kimi-k2-6: window 262144 output 256000 efforts [] images
    8, 1, 54, 32, 128, 7, 0, 35,
    // moonshotai/kimi-k2-6: window 262144 output 262144 efforts [] images costs 950/160/950/4000
    9, 0, 166, 128, 7, 0, 7, 65, 103, 65, 17,
    // /kimi-k2-7-code: window 262144 output 256000 efforts [] images
    8, 6, 55, 45, 99, 111, 100, 101, 32, 128, 7, 0, 35,
    // moonshotai/kimi-k2-7-code: window 262144 output 262144 efforts [] images costs 950/190/950/4000
    14, 0, 166, 128, 7, 0, 7, 65, 104, 65, 17,
    // /kimi-k2-7-code-highspeed: window 262144 output 65536 efforts [] images
    14, 10, 45, 104, 105, 103, 104, 115, 112, 101, 101, 100, 32, 128, 7, 0, 6,
    // moonshotai/kimi-k2-7-code-highspeed: window 262144 output 262144 efforts [] images costs 1900/380/1900/8000
    24, 0, 166, 128, 7, 0, 7, 88, 105, 88, 39,
    // /kimi-k2-thinking: window 256000 output 100000 efforts [] no images
    8, 8, 116, 104, 105, 110, 107, 105, 110, 103, 16, 128, 35, 0, 81,
    // /kimi-k3: window 1048576 output 1024000 efforts ["low", "high", "max"] images
    6, 1, 51, 32, 212, 4, 0, 99,
    // moonshotai/kimi-k3: window 1048576 output 1048576 efforts ["low", "high", "max"] images costs 3000/300/3000/15000
    7, 0, 166, 212, 4, 0, 4, 77, 26, 77, 40,
    // /kimi-k3-1-pro: window 1048576 output 943718 efforts ["low", "high", "max"] images
    7, 6, 45, 49, 45, 112, 114, 111, 32, 212, 4, 0, 97,
    // moonshotai/kimi-k3-1-pro: window 1048576 output 1048576 efforts ["low", "high", "max"] images costs 2000/200/2000/10000
    13, 0, 166, 212, 4, 0, 4, 13, 12, 13, 10,
    // /kimi-k3-1-pro-highspeed: window 1048576 output 1048576 efforts ["low", "high", "max"] images
    13, 10, 45, 104, 105, 103, 104, 115, 112, 101, 101, 100, 32, 212, 4, 0, 4,
    // moonshotai/kimi-k3-1-pro-highspeed: window 1048576 output 1048576 efforts ["low", "high", "max"] images costs 4000/200/4000/20000
    23, 0, 166, 212, 4, 0, 4, 17, 12, 17, 32,
    // /kimi-k3-fast: window 1000000 output 1000000 efforts ["low", "medium", "high", "max"] images
    8, 4, 102, 97, 115, 116, 32, 220, 2, 0, 2,
    // /ling-3-0-flash: window 262144 output 32768 efforts [] no images
    0, 14, 108, 105, 110, 103, 45, 51, 45, 48, 45, 102, 108, 97, 115, 104, 16, 128, 7, 0, 15,
    // /ling-3-1-flash: window 262144 output 32768 efforts [] no images
    7, 7, 49, 45, 102, 108, 97, 115, 104, 16, 128, 7, 0, 15,
    // /ling-3-2-flash: window 262144 output 32768 efforts [] images
    7, 7, 50, 45, 102, 108, 97, 115, 104, 32, 128, 7, 0, 15,
    // /llama-3-1-8b-instruct: window 128000 output 4096 efforts [] no images
    1, 20, 108, 97, 109, 97, 45, 51, 45, 49, 45, 56, 98, 45, 105, 110, 115, 116, 114, 117, 99, 116, 16, 128, 1, 0, 112,
    // /llama-3-3-70b-instruct: window 128000 output 16384 efforts [] no images
    8, 14, 51, 45, 55, 48, 98, 45, 105, 110, 115, 116, 114, 117, 99, 116, 16, 128, 1, 0, 24,
    // /mimo-v2-6-flash: window 1048576 output 131072 efforts [] images
    0, 15, 109, 105, 109, 111, 45, 118, 50, 45, 54, 45, 102, 108, 97, 115, 104, 32, 128, 4, 0, 3,
    // /mimo-v2-6-pro: window 1048576 output 131072 efforts [] images
    10, 3, 112, 114, 111, 32, 128, 4, 0, 3,
    // /mimo-v2-6-pro-ultraspeed: window 1048576 output 131072 efforts [] images
    13, 11, 45, 117, 108, 116, 114, 97, 115, 112, 101, 101, 100, 32, 128, 4, 0, 3,
    // /minimax-m2: window 204000 output 128000 efforts [] no images
    2, 8, 110, 105, 109, 97, 120, 45, 109, 50, 16, 128, 125, 0, 1,
    // minimax/minimax-m2: window 204800 output 131072 efforts [] no images costs 300/300/300/1200
    10, 0, 149, 128, 41, 0, 3, 26, 26, 26, 31,
    // /minimax-m2-1: window 200000 output 131072 efforts [] no images
    10, 2, 45, 49, 16, 128, 22, 0, 3,
    // minimax/minimax-m2-1: window 204800 output 131072 efforts [] no images costs 300/30/375/1200
    12, 0, 149, 128, 41, 0, 3, 26, 52, 73, 31,
    // /minimax-m2-5: window 196608 output 65536 efforts [] no images
    11, 1, 53, 16, 128, 95, 0, 6,
    // minimax/minimax-m2-5: window 204800 output 131072 efforts [] no images costs 300/30/375/1200
    12, 0, 149, 128, 41, 0, 3, 26, 52, 73, 31,
    // /minimax-m2-5-highspeed: window 204800 output 131072 efforts [] no images
    12, 10, 45, 104, 105, 103, 104, 115, 112, 101, 101, 100, 16, 128, 41, 0, 3,
    // minimax/minimax-m2-5-highspeed: window 204800 output 131072 efforts [] no images costs 600/30/600/2400
    22, 0, 149, 128, 41, 0, 3, 20, 52, 20, 76,
    // /minimax-m2-7: window 196608 output 131072 efforts [] no images
    11, 1, 55, 16, 128, 95, 0, 3,
    // minimax/minimax-m2-7: window 204800 output 131072 efforts [] no images costs 300/60/375/1200
    12, 0, 149, 128, 41, 0, 3, 26, 72, 73, 31,
    // /minimax-m2-7-highspeed: window 204800 output 131072 efforts [] no images
    12, 10, 45, 104, 105, 103, 104, 115, 112, 101, 101, 100, 16, 128, 41, 0, 3,
    // minimax/minimax-m2-7-highspeed: window 204800 output 131072 efforts [] no images costs 600/60/600/2400
    22, 0, 149, 128, 41, 0, 3, 20, 72, 20, 76,
    // /minimax-m3: window 524288 output 262144 efforts [] images
    9, 1, 51, 32, 128, 36, 0, 7,
    // minimax/minimax-m3: window 1000000 output 524288 efforts [] images costs 300/60/300/1200, over 512000 costs 600/120/600/2400
    10, 0, 229, 128, 2, 0, 36, 26, 72, 26, 31, 20, 102, 20, 76, 128, 128,
    // /minimax-m3-1-flash: window 1000000 output 524288 efforts ["low", "medium", "high", "xhigh", "max"] images
    10, 8, 45, 49, 45, 102, 108, 97, 115, 104, 32, 252, 2, 0, 36,
    // minimax/minimax-m3-1-flash: window 1000000 output 524288 efforts ["low", "medium", "high", "xhigh", "max"] images costs 150/15/150/600
    18, 0, 165, 252, 2, 0, 36, 46, 100, 46, 20,
    // /minimax-m4: window 1000000 output 262144 efforts ["low", "medium", "high", "xhigh", "max"] images
    9, 1, 52, 32, 252, 2, 0, 7,
    // minimax/minimax-m4: window 1000000 output 262144 efforts ["low", "medium", "high", "xhigh", "max"] images costs 800/50/800/3100
    10, 0, 165, 252, 2, 0, 7, 48, 53, 48, 109,
    // /minimax-m4-highspeed: window 1000000 output 262144 efforts ["low", "medium", "high", "xhigh", "max"] images
    10, 10, 45, 104, 105, 103, 104, 115, 112, 101, 101, 100, 32, 252, 2, 0, 7,
    // minimax/minimax-m4-highspeed: window 1000000 output 262144 efforts ["low", "medium", "high", "xhigh", "max"] images costs 1600/100/1600/6200
    20, 0, 165, 252, 2, 0, 7, 74, 19, 74, 114,
    // /ministral-14b-2512: window 262144 output 209715 efforts [] images
    4, 14, 115, 116, 114, 97, 108, 45, 49, 52, 98, 45, 50, 53, 49, 50, 32, 128, 7, 0, 71,
    // /ministral-3b-2512: window 131072 output 104857 efforts [] images
    10, 7, 51, 98, 45, 50, 53, 49, 50, 32, 128, 3, 0, 121,
    // /ministral-8b-2512: window 262144 output 209715 efforts [] images
    10, 7, 56, 98, 45, 50, 53, 49, 50, 32, 128, 7, 0, 71,
    // /mistral-5-flash: window 1048576 output 262144 efforts ["low", "high", "max"] images
    2, 13, 115, 116, 114, 97, 108, 45, 53, 45, 102, 108, 97, 115, 104, 32, 212, 4, 0, 7,
    // /mistral-5-nano: window 1048576 output 262144 efforts ["low", "high", "max"] images
    10, 4, 110, 97, 110, 111, 32, 212, 4, 0, 7,
    // /mistral-large-2512: window 262144 output 128000 efforts [] images
    8, 10, 108, 97, 114, 103, 101, 45, 50, 53, 49, 50, 32, 128, 7, 0, 1,
    // /mistral-large-4: window 524288 output 262144 efforts ["high"] images
    14, 1, 52, 32, 144, 36, 0, 7,
    // /mistral-medium-3-5: window 262144 output 209715 efforts ["none", "high"] images
    8, 10, 109, 101, 100, 105, 117, 109, 45, 51, 45, 53, 32, 145, 7, 0, 71,
    // /mistral-small-2603: window 262144 output 209715 efforts ["none", "high"] images
    8, 10, 115, 109, 97, 108, 108, 45, 50, 54, 48, 51, 32, 145, 7, 0, 71,
    // /muse-ember-1-0: window 1048576 output 524288 efforts ["minimal", "low", "medium", "high", "xhigh", "max"] images
    1, 13, 117, 115, 101, 45, 101, 109, 98, 101, 114, 45, 49, 45, 48, 32, 254, 4, 0, 36,
    // /muse-ember-1-1: window 1048576 output 524288 efforts ["minimal", "low", "medium", "high", "xhigh", "max"] images
    13, 1, 49, 32, 254, 4, 0, 36,
    // /muse-glimmer-1-5: window 1048576 output 943718 efforts ["low", "medium", "high", "xhigh"] images
    5, 11, 103, 108, 105, 109, 109, 101, 114, 45, 49, 45, 53, 32, 188, 4, 0, 97,
    // /muse-glimmer-30b: window 131072 output 32768 efforts ["low", "medium", "high", "xhigh"] images
    13, 3, 51, 48, 98, 32, 188, 3, 0, 15,
    // /muse-spark-1-1: window 1048576 output 131072 efforts ["minimal", "low", "medium", "high", "xhigh"] images
    5, 9, 115, 112, 97, 114, 107, 45, 49, 45, 49, 32, 190, 4, 0, 3,
    // /muse-spark-1-2: window 1048576 output 131072 efforts ["minimal", "low", "medium", "high", "xhigh"] images
    13, 1, 50, 32, 190, 4, 0, 3,
    // /muse-spark-1-3: window 1048576 output 131072 efforts ["minimal", "low", "medium", "high", "xhigh", "max"] images
    13, 1, 51, 32, 254, 4, 0, 3,
    // /muse-spark-open: window 1048576 output 131072 efforts ["low", "medium", "high", "xhigh"] images
    11, 4, 111, 112, 101, 110, 32, 188, 4, 0, 3,
    // /muse-wonder-1-0: window 1048576 output 131072 efforts ["minimal", "low", "medium", "high", "xhigh", "max"] images
    5, 10, 119, 111, 110, 100, 101, 114, 45, 49, 45, 48, 32, 254, 4, 0, 3,
    // /nemotron-3-5-super-vl: window 262144 output 8192 efforts ["none", "high"] images
    0, 21, 110, 101, 109, 111, 116, 114, 111, 110, 45, 51, 45, 53, 45, 115, 117, 112, 101, 114, 45, 118, 108, 32, 145, 7, 0, 68,
    // /nemotron-3-super-120b-a12b: window 262144 output 16384 efforts ["none", "low", "medium"] no images
    11, 15, 115, 117, 112, 101, 114, 45, 49, 50, 48, 98, 45, 97, 49, 50, 98, 16, 141, 7, 0, 24,
    // /nemotron-3-ultra-550b-a55b: window 262144 output 65536 efforts ["none", "medium", "high"] no images
    11, 15, 117, 108, 116, 114, 97, 45, 53, 53, 48, 98, 45, 97, 53, 53, 98, 16, 153, 7, 0, 6,
    // /o3: window 200000 output 100000 efforts ["low", "medium", "high"] images
    0, 2, 111, 51, 32, 156, 22, 0, 81,
    // /qwen-flash: window 1000000 output 32768 efforts [] no images
    0, 10, 113, 119, 101, 110, 45, 102, 108, 97, 115, 104, 16, 128, 2, 0, 15,
    // /qwen-plus: window 1000000 output 32768 efforts [] no images
    5, 4, 112, 108, 117, 115, 16, 128, 2, 0, 15,
    // /qwen3-14b: window 40960 output 16384 efforts [] no images
    4, 5, 51, 45, 49, 52, 98, 16, 128, 91, 0, 24,
    // /qwen3-235b-a22b-instruct-2507: window 250000 output 16384 efforts [] no images
    6, 23, 50, 51, 53, 98, 45, 97, 50, 50, 98, 45, 105, 110, 115, 116, 114, 117, 99, 116, 45, 50, 53, 48, 55, 16, 128, 126, 0, 24,
    // /qwen3-30b-a3b: window 40960 output 8192 efforts [] no images
    6, 7, 51, 48, 98, 45, 97, 51, 98, 16, 128, 91, 0, 68,
    // /qwen3-30b-a3b-instruct-2507: window 262000 output 16384 efforts [] no images
    13, 14, 45, 105, 110, 115, 116, 114, 117, 99, 116, 45, 50, 53, 48, 55, 16, 128, 45, 0, 24,
    // /qwen3-32b: window 40000 output 16384 efforts [] no images
    7, 2, 50, 98, 16, 128, 43, 0, 24,
    // /qwen3-5-122b-a10b: window 262144 output 65536 efforts [] images
    6, 11, 53, 45, 49, 50, 50, 98, 45, 97, 49, 48, 98, 32, 128, 7, 0, 6,
    // /qwen3-5-27b: window 262144 output 65536 efforts [] images
    8, 3, 50, 55, 98, 32, 128, 7, 0, 6,
    // /qwen3-5-35b-a3b: window 262144 output 65536 efforts [] images
    8, 7, 51, 53, 98, 45, 97, 51, 98, 32, 128, 7, 0, 6,
    // /qwen3-5-397b-a17b: window 262000 output 65536 efforts [] images
    9, 8, 57, 55, 98, 45, 97, 49, 55, 98, 32, 128, 45, 0, 6,
    // /qwen3-5-9b: window 262144 output 32768 efforts [] images
    8, 2, 57, 98, 32, 128, 7, 0, 15,
    // /qwen3-5-flash: window 1000000 output 65536 efforts [] images
    8, 5, 102, 108, 97, 115, 104, 32, 128, 2, 0, 6,
    // /qwen3-5-plus: window 1000000 output 65536 efforts [] images
    8, 4, 112, 108, 117, 115, 32, 128, 2, 0, 6,
    // /qwen3-6-27b: window 256000 output 32768 efforts [] images
    6, 5, 54, 45, 50, 55, 98, 32, 128, 35, 0, 15,
    // /qwen3-6-35b-a3b: window 262144 output 65536 efforts [] images
    8, 7, 51, 53, 98, 45, 97, 51, 98, 32, 128, 7, 0, 6,
    // /qwen3-6-flash: window 1000000 output 65536 efforts [] images
    8, 5, 102, 108, 97, 115, 104, 32, 128, 2, 0, 6,
    // /qwen3-6-plus: window 991000 output 65536 efforts [] images
    8, 4, 112, 108, 117, 115, 32, 128, 83, 0, 6,
    // /qwen3-7-flash: window 991000 output 65536 efforts [] images
    6, 7, 55, 45, 102, 108, 97, 115, 104, 32, 128, 83, 0, 6,
    // /qwen3-7-max: window 1000000 output 67072 efforts [] no images
    8, 3, 109, 97, 120, 16, 128, 2, 0, 120,
    // /qwen3-7-plus: window 1000000 output 65536 efforts [] images
    8, 4, 112, 108, 117, 115, 32, 128, 2, 0, 6,
    // /qwen3-8-2-4t-a95b: window 262144 output 131072 efforts ["low", "medium", "xhigh"] no images
    6, 11, 56, 45, 50, 45, 52, 116, 45, 97, 57, 53, 98, 16, 172, 7, 0, 3,
    // /qwen3-8-27b: window 262144 output 128000 efforts ["low", "medium", "xhigh"] images
    9, 2, 55, 98, 32, 172, 7, 0, 1,
    // /qwen3-8-flash: window 1000000 output 131072 efforts ["low", "medium", "xhigh"] images
    8, 5, 102, 108, 97, 115, 104, 32, 172, 2, 0, 3,
    // /qwen3-8-flash-next: window 262144 output 64000 efforts ["low", "medium", "xhigh"] images
    13, 5, 45, 110, 101, 120, 116, 32, 172, 7, 0, 44,
    // /qwen3-8-max: window 1000000 output 131072 efforts ["low", "medium", "xhigh"] images
    8, 3, 109, 97, 120, 32, 172, 2, 0, 3,
    // /qwen3-8-max-0902: window 991808 input 991000 output 131072 efforts ["low", "medium", "xhigh"] images
    11, 5, 45, 48, 57, 48, 50, 32, 172, 98, 83, 3,
    // /qwen3-8-omni-flash: window 1000000 output 131072 efforts ["none", "low", "medium", "xhigh"] images
    8, 10, 111, 109, 110, 105, 45, 102, 108, 97, 115, 104, 32, 173, 2, 0, 3,
    // /qwen3-coder-30b-a3b-instruct: window 262000 output 65536 efforts [] no images
    6, 22, 99, 111, 100, 101, 114, 45, 51, 48, 98, 45, 97, 51, 98, 45, 105, 110, 115, 116, 114, 117, 99, 116, 16, 128, 45, 0, 6,
    // /qwen3-coder-480b-a35b-instruct: window 262000 output 65536 efforts [] no images
    12, 18, 52, 56, 48, 98, 45, 97, 51, 53, 98, 45, 105, 110, 115, 116, 114, 117, 99, 116, 16, 128, 45, 0, 6,
    // /qwen3-coder-flash: window 1000000 output 65536 efforts [] no images
    12, 5, 102, 108, 97, 115, 104, 16, 128, 2, 0, 6,
    // /qwen3-coder-next: window 262144 output 65536 efforts [] no images
    12, 4, 110, 101, 120, 116, 16, 128, 7, 0, 6,
    // /qwen3-next-80b-a3b-instruct: window 131072 output 16384 efforts [] no images
    6, 21, 110, 101, 120, 116, 45, 56, 48, 98, 45, 97, 51, 98, 45, 105, 110, 115, 116, 114, 117, 99, 116, 16, 128, 3, 0, 24,
    // /qwen3-vl-235b-a22b-instruct: window 131072 output 32768 efforts [] images
    6, 21, 118, 108, 45, 50, 51, 53, 98, 45, 97, 50, 50, 98, 45, 105, 110, 115, 116, 114, 117, 99, 116, 32, 128, 3, 0, 15,
    // /qwen3-vl-30b-a3b-instruct: window 131072 output 16384 efforts [] images
    9, 16, 51, 48, 98, 45, 97, 51, 98, 45, 105, 110, 115, 116, 114, 117, 99, 116, 32, 128, 3, 0, 24,
    // /qwen3-vl-8b-instruct: window 262000 output 32768 efforts [] images
    9, 11, 56, 98, 45, 105, 110, 115, 116, 114, 117, 99, 116, 32, 128, 45, 0, 15,
    // /qwen3-vl-plus: window 262000 output 32768 efforts [] images
    9, 4, 112, 108, 117, 115, 32, 128, 45, 0, 15,
    // /qwen4-35b-a3b: window 1000000 input 991808 output 65536 efforts ["none", "low", "high", "xhigh"] images
    4, 9, 52, 45, 51, 53, 98, 45, 97, 51, 98, 32, 181, 2, 98, 6,
    // /qwen4-max: window 1000000 output 131072 efforts ["none", "low", "high", "xhigh"] images
    6, 3, 109, 97, 120, 32, 181, 2, 0, 3,
    // /step-3-5-flash: window 256000 output 256000 efforts ["low", "high"] no images
    0, 14, 115, 116, 101, 112, 45, 51, 45, 53, 45, 102, 108, 97, 115, 104, 16, 148, 35, 0, 35,
    // /step-3-7-flash: window 256000 output 256000 efforts ["low", "medium", "high"] images
    7, 7, 55, 45, 102, 108, 97, 115, 104, 32, 156, 35, 0, 35,
    // /step-5: window 1000000 output 64000 efforts ["low", "medium", "high", "xhigh", "max"] images
    5, 1, 53, 32, 252, 2, 0, 44,
    // /step-5-preview: window 1000000 output 65536 efforts ["low", "medium", "high"] images
    6, 8, 45, 112, 114, 101, 118, 105, 101, 119, 32, 156, 2, 0, 6,
];
