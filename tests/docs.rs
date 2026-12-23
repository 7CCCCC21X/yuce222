//! 文档和代码保持一致：参数说明由程序生成，配置模板能直接用。

use preopen::config::{keys, names, Config, Env};

fn root(path: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
}

#[test]
fn the_parameter_page_is_up_to_date() {
    let (path, want) = (root("docs/参数说明.md"), names::document());
    if std::env::var_os("UPDATE_DOCS").is_some() {
        std::fs::write(&path, &want).unwrap();
    }
    assert_eq!(std::fs::read_to_string(&path).unwrap_or_default(), want, "运行 UPDATE_DOCS=1 cargo test --test docs 重新生成");
}

#[test]
fn the_example_config_works_as_it_is() {
    let path = root("deploy/.env.example");
    let env: Env = preopen::cli::read_env_file(&path).unwrap();
    assert!(names::unknown(&env).is_empty(), "{:?}", names::unknown(&env));
    let c = Config::load(&env);
    assert!(c.safe.is_empty(), "{}", c.safe);
    assert!(c.dry_run && c.secrets.private_key.is_none() && !c.live_problem("0x").is_empty(), "模板必须是模拟运行、不带任何密钥");
    // 注释掉的也算：每个变量都要能在模板里找到
    let text = std::fs::read_to_string(&path).unwrap();
    let missing: Vec<&str> = names::FILE_ONLY
        .iter()
        .map(|x| x.0)
        .chain(keys::all().iter().filter(|s| s.card.is_none()).map(|s| s.key.as_str()))
        .filter(|n| !text.lines().any(|l| l.trim_start_matches(['#', ' ']).starts_with(&format!("{n}="))))
        .collect();
    assert!(missing.is_empty(), "模板里没有：{missing:?}");
    // 模板里写出来的值就是默认值，除了明说改过的
    let base = Config::from_env(&Env::new()).unwrap();
    for (k, v) in &env {
        if let Some(s) = keys::find(k) {
            assert_eq!(&keys::value_of(&base, &s.key), v, "{k} 和默认值不同");
        }
    }
}
