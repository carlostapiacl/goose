# Walks the two tests through one interleaving, step by step, and logs the paths used.
def sub(path, old, new):
    s = open(path).read()
    assert s.count(old) == 1, (path, s.count(old))
    open(path, "w").write(s.replace(old, new))

with open("crates/goose/src/lib.rs", "a") as f:
    f.write('''
#[allow(dead_code)]
pub(crate) mod race {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};
    static STEP: AtomicU32 = AtomicU32::new(0);
    pub fn reach(step: u32) {
        STEP.fetch_max(step, Ordering::SeqCst);
    }
    pub fn wait(step: u32, who: &str) {
        let start = Instant::now();
        while STEP.load(Ordering::SeqCst) < step {
            if start.elapsed() > Duration::from_secs(2) {
                eprintln!("RACE {who}: step {step} not reached in 2s");
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        eprintln!("RACE {who}: step {step} reached");
    }
    pub struct ReachOnDrop(pub u32);
    impl Drop for ReachOnDrop {
        fn drop(&mut self) {
            reach(self.0);
        }
    }
}
''')

# 1: the provider test holds env_lock with its own root set.
# 2: the apps test has set its root. The provider test now resolves its path.
# 3: the provider test is about to rename its temporary file into place.
# 4: the apps test has deleted its root.
root = "std::env::var_os(\"GOOSE_PATH_ROOT\")"
sub("crates/goose/src/config/declarative_providers.rs",
    "    let file_path = custom_provider_file_path(&provider.name)?;\n    write_private_file(&file_path, &json_content)?;",
    f'''    eprintln!("RACE provider: root before {{:?}}", {root});
    crate::race::reach(1);
    crate::race::wait(2, "provider");
    let file_path = custom_provider_file_path(&provider.name)?;
    eprintln!("RACE provider: writes {{file_path:?}}");
    write_private_file(&file_path, &json_content)?;''')
sub("crates/goose/src/providers/private_file.rs",
    "    temporary.as_file().sync_all()?;\n    persist_private_temporary_file(temporary, &write_path)?;",
    '''    temporary.as_file().sync_all()?;
    crate::race::reach(3);
    crate::race::wait(4, "provider");
    persist_private_temporary_file(temporary, &write_path)?;''')
apps = "crates/goose/src/acp/server/apps.rs"
sub(apps, "        let root = TempDir::new().unwrap();\n",
    '''        let _deleted = crate::race::ReachOnDrop(4);
        crate::race::wait(1, "apps");
        let root = TempDir::new().unwrap();
''')
sub(apps, "        test();\n",
    f'''        test();
        eprintln!("RACE apps: root {{:?}}", {root});
        crate::race::reach(2);
        crate::race::wait(3, "apps");
''')
