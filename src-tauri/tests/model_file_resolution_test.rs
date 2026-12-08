use std::path::PathBuf;
use firefly_ai_engine_lib::server::api::{find_model_file, is_companion_gguf_file};

#[test]
fn test_is_companion_gguf_file_excludes_mmproj_dspark_dflash_draft() {
    assert!(is_companion_gguf_file("mmproj-model-f16.gguf"));
    assert!(is_companion_gguf_file("MiniCPM5-2.6B-DSpark.gguf"));
    assert!(is_companion_gguf_file("minicpm5-dflash-q8_0.gguf"));
    assert!(is_companion_gguf_file("qwen3-0.6b-draft-q4_k_m.gguf"));

    assert!(!is_companion_gguf_file("MiniCPM5-2B-Q4_K_M.gguf"));
    assert!(!is_companion_gguf_file("MiniCPM5-1B-Q4_K_M.gguf"));
    assert!(!is_companion_gguf_file("MiniCPM-V-4_6-Q4_K_M.gguf"));
    // 词边界保护：不得误杀含 draft 子串的普通英文词主模型
    assert!(!is_companion_gguf_file("Draftsman-7B-Q4_K_M.gguf"));
}

#[test]
fn test_find_model_file_never_selects_dspark_over_main_minicpm5_2b() {
    let models_dir = PathBuf::from(r"D:\llm");
    let dspark_path = models_dir.join(r"hub\models\OpenBMB\MiniCPM5-2B-DSpark-GGUF\MiniCPM5-2.6B-DSpark.gguf");
    let main_path = models_dir.join(r"hub\models\OpenBMB\MiniCPM5-2B-gguf\MiniCPM5-2B-Q4_K_M.gguf");

    // 按字典序 DSpark 目录排在主模型目录之前（真实复现顺序）
    let all_ggufs = vec![
        (dspark_path.clone(), "MiniCPM5-2.6B-DSpark.gguf".to_string()),
        (main_path.clone(), "MiniCPM5-2B-Q4_K_M.gguf".to_string()),
    ];

    // 1. 带量化标签与源后缀
    assert_eq!(
        find_model_file("OpenBMB/MiniCPM5-2B-gguf:Q4_K_M@modelscope", &models_dir, &all_ggufs),
        Some(main_path.clone()),
        "必须命中主模型而非 DSpark 草稿模型"
    );

    // 2. 不带量化标签（历史最容易因字典序与无边界 repo_nogguf 误中 DSpark）
    assert_eq!(
        find_model_file("OpenBMB/MiniCPM5-2B-gguf", &models_dir, &all_ggufs),
        Some(main_path.clone()),
        "无量化标签时也必须命中主模型，绝不可误中 MiniCPM5-2B-DSpark-GGUF"
    );

    // 3. 直接传入 DSpark 路径或文件名必须返回 None
    assert_eq!(
        find_model_file(dspark_path.to_str().unwrap(), &models_dir, &all_ggufs),
        None,
        "显式传入 DSpark 路径也不得作为主模型返回"
    );

    // 4. 仅存在 DSpark 文件、主模型缺失时必须返回 None
    let only_dspark = vec![(dspark_path.clone(), "MiniCPM5-2.6B-DSpark.gguf".to_string())];
    assert_eq!(
        find_model_file("OpenBMB/MiniCPM5-2B-gguf:Q4_K_M@modelscope", &models_dir, &only_dspark),
        None,
        "主模型缺失时绝不可降级选中 DSpark 草稿模型"
    );

    // 5. HuggingFace 缓存路径带 -gguf 后缀差异仍可精准命中且不被 DSpark 抢占
    let hf_main = models_dir.join(r"models--OpenBMB--MiniCPM5-2B-gguf\snapshots\abc123\MiniCPM5-2B-Q4_K_M.gguf");
    let hf_ggufs = vec![
        (dspark_path.clone(), "MiniCPM5-2.6B-DSpark.gguf".to_string()),
        (hf_main.clone(), "MiniCPM5-2B-Q4_K_M.gguf".to_string()),
    ];
    assert_eq!(
        find_model_file("OpenBMB/MiniCPM5-2B:Q4_K_M@huggingface", &models_dir, &hf_ggufs),
        Some(hf_main),
        "HF 缓存路径存在 -gguf 后缀差异时必须正确命中主模型"
    );

    // 6. 根目录平铺单文件仍可由步骤 5 正常接住
    let flat_main = models_dir.join("MiniCPM5-2B-Q4_K_M.gguf");
    let flat_ggufs = vec![(flat_main.clone(), "MiniCPM5-2B-Q4_K_M.gguf".to_string())];
    assert_eq!(
        find_model_file("OpenBMB/MiniCPM5-2B-gguf:Q4_K_M", &models_dir, &flat_ggufs),
        Some(flat_main),
        "models_dir 根目录平铺主模型文件必须正常命中"
    );
}
