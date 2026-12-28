use serde_json::Value;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};
use tempfile::TempDir;

fn test_dir() -> TempDir {
    let d = tempfile::tempdir().unwrap();
    fs::create_dir(d.path().join("project")).unwrap();
    d
}
fn cmd(d: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_hpcbox"));
    c.current_dir(d);
    c
}
fn plan(d: &Path, config: &str) -> Output {
    fs::write(d.join("test.toml"), config).unwrap();
    cmd(d)
        .args(["plan", "--config", "test.toml"])
        .output()
        .unwrap()
}
fn refused(out: Output, why: &str) {
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(why),
        "{out:?}"
    );
}

#[test]
fn plan_does_not_create_state_or_print_values() {
    let d = test_dir();
    let out = cmd(d.path())
        .env("EXAMPLE", "hidden-value")
        .args([
            "plan",
            "--workspace",
            "project",
            "--env",
            "EXAMPLE",
            "--set",
            "COLOR=hidden-value",
            "--state",
            "new/state",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["network"], "none");
    assert_eq!(v["view"]["workspace"]["target"], "/work");
    assert!(v["slurm"].is_null());
    assert!(!String::from_utf8(out.stdout)
        .unwrap()
        .contains("hidden-value"));
    assert!(!d.path().join("new").exists());
}

#[test]
fn reject_state_in_workspace_and_policy_in_writable_directory() {
    let d = test_dir();
    refused(
        plan(d.path(), "workspace='project'\nstate='project/inside'"),
        "disjoint",
    );
    refused(plan(d.path(), "workspace='.'"), "outside writable mounts");
    let etc = d.path().join("other");
    std::os::unix::fs::symlink(d.path().join("project"), etc).unwrap();
    refused(
        plan(d.path(), "workspace='project'\nstate='other/inside'"),
        "symbolic link",
    );
    let p = d.path().join("state");
    fs::create_dir(&p).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    refused(
        cmd(d.path())
            .args(["run", "-w", "project", "--state", "state", "--", "true"])
            .output()
            .unwrap(),
        "0700",
    );
}

#[test]
fn mount_policy_is_disjoint_and_explicit() {
    let d = test_dir();
    let p = d.path();
    fs::create_dir(p.join("data")).unwrap();
    for target in [
        "/work/subdir",
        "/run/munge",
        "/etc",
        "/tmp",
        "/var/run",
        "/box/bin",
        "/proc",
        "/dev",
        "/usr",
        "/bin",
        "/home/box",
        "/data/../work",
        "/",
        "relative",
    ] {
        let out = cmd(p)
            .args(["plan", "-w", "project", "--ro", &format!("data={target}")])
            .output()
            .unwrap();
        assert!(!out.status.success(), "target {target}");
    }
    for source in [
        "/dev", "/proc", "/run", "/tmp", "/etc", "/home", "/", "project",
    ] {
        let out = cmd(p)
            .args(["plan", "-w", "project", "--ro", &format!("{source}=/data")])
            .output()
            .unwrap();
        assert!(!out.status.success(), "source {source}");
    }
    let ok=plan(p,"workspace='project'\nworkspace_target='/rcb/workspace'\n[[mounts]]\nsource='data'\ntarget='/rcb/input'");
    assert!(ok.status.success(), "{ok:?}");
}

#[test]
fn slurm_helpers_need_a_trusted_search_directory() {
    let d = test_dir();
    let p = d.path();
    // Checking each resolved binary alone is insufficient for plugins that
    // execute additional tools by name.
    for subdir in ["project/slurm", "state/slurm", "extra:dir"] {
        let bin = p.join(subdir);
        fs::create_dir_all(&bin).unwrap();
        for tool in ["sbatch", "squeue", "sacct", "scancel"] {
            std::os::unix::fs::symlink("/usr/bin/true", bin.join(tool)).unwrap();
        }
        let config = format!(
            "workspace='project'\nstate='state'\n[slurm]\nbin_dir='{}'",
            bin.display()
        );
        refused(plan(p, &config), "Slurm bin directory");
    }
}

#[test]
fn multi_node_requires_trusted_srun_and_explicit_limits() {
    let d = test_dir();
    let p = d.path();
    let bin = p.join("bin");
    fs::create_dir(&bin).unwrap();
    for tool in ["sbatch", "squeue", "sacct", "scancel"] {
        std::os::unix::fs::symlink("/usr/bin/true", bin.join(tool)).unwrap();
    }
    let base = format!(
        "workspace='project'\nstate='state'\n[slurm]\nbin_dir='{}'\n",
        bin.display()
    );
    let check = |settings: &str| plan(p, &format!("{base}{settings}"));
    let single: Value = serde_json::from_slice(&check("").stdout).unwrap();
    assert_eq!(single["slurm"]["max_nodes"], 1);
    refused(check("max_nodes=0"), "invalid Slurm limits");
    refused(check("max_nodes=2"), "missing srun");
    refused(check("allowed_argv=[]"), "allowed_argv");
    refused(check("allowed_argv=['command']"), "absolute executable");
    std::os::unix::fs::symlink(p.join("project"), bin.join("srun")).unwrap();
    refused(check("max_nodes=2"), "scheduler binary");
    fs::remove_file(bin.join("srun")).unwrap();
    std::os::unix::fs::symlink("/usr/bin/true", bin.join("srun")).unwrap();
    let out = check("max_nodes=2\nallowed_argv=['/bin/true']");
    assert!(out.status.success(), "{out:?}");
    let plan: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["slurm"]["job_network"], "none");
    assert_eq!(plan["slurm"]["max_nodes"], 2);
}

#[test]
fn invalid_policies_fail_closed() {
    let d = test_dir();
    let p = d.path();
    refused(
        plan(p, "workspace='project'\nnetwork_typo='host'"),
        "unknown field",
    );
    refused(
        plan(p, "workspace='project'\n[env]\nLD_PRELOAD='/work/plugin'"),
        "reserved",
    );
    refused(plan(p, "workspace='project'\n[slurm]"), "shared");
    refused(
        plan(p, "workspace='project'\n[limits]\ntimeout_secs=0"),
        "positive",
    );
    refused(plan(p,"workspace='project'\n[env]\nKEY='secret'\n[[api]]\nport=8010\norigin='https://example.com'\npaths=['/v1/messages']\nkey_env='KEY'"),"must remain outside");
    refused(
        plan(p, "workspace='project'\njob_env=['CACHE']"),
        "neither [env] nor --set",
    );
    let api = "workspace='project'\n[[api]]\nport=8081\n";
    for s in [
        "origin='http://example.org'\npaths=['/v1/messages']",
        "origin='https://user@example.org'\npaths=['/']",
        "origin='https://example.org'\npaths=['/x/../y']",
        "origin='https://example.org'\npaths=['//host']",
        "origin='https://example.org/login'\npaths=['/x']",
        "origin='https://example.org'\npaths=['/v1/*']",
    ] {
        assert!(!plan(p, &format!("{api}{s}")).status.success(), "{s}");
    }
}

#[test]
fn explicit_config_only_and_relative_to_its_location() {
    let d = test_dir();
    let p = d.path();
    fs::write(p.join("project").join("hpcbox.toml"), "network='host'").unwrap();
    let out = cmd(&p.join("project"))
        .args(["plan", "-w", "."])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["network"],
        "none"
    );
    fs::write(p.join("run.toml"), "workspace='project'\nread_only=true").unwrap();
    let out = cmd(&p.join("project"))
        .args(["plan", "-c", "../run.toml"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let parsed = serde_json::from_slice::<Value>(&out.stdout).unwrap();
    assert_eq!(parsed["view"]["workspace"]["writable"], false);
    assert_eq!(
        parsed["view"]["workspace"]["source"],
        p.join("project").canonicalize().unwrap().to_str().unwrap()
    );
}
#[test]
fn profiles_resolve_paths_separately_and_never_override_each_other() {
    let d = test_dir();
    let p = d.path();
    let extra = p.join("extra");
    fs::create_dir(&extra).unwrap();
    fs::write(extra.join("data"), "data").unwrap();
    fs::write(
        p.join("base.toml"),
        "workspace='project'\nnetwork='none'\n[env]\nA='a'",
    )
    .unwrap();
    let add = extra.join("add.toml");
    fs::write(
        &add,
        "state='../state'\njob_env=['A','B']\n[env]\nB='b'\n[[mounts]]\nsource='data'\ntarget='/data'",
    )
    .unwrap();
    let call = || {
        cmd(p)
            .args([
                "plan",
                "-c",
                "base.toml",
                "-c",
                "extra/add.toml",
                "--tool",
                "/usr/bin/true",
            ])
            .output()
            .unwrap()
    };
    let out = call();
    assert!(out.status.success(), "{out:?}");
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        parsed["view"]["mounts"][0]["source"],
        extra.join("data").to_str().unwrap()
    );
    assert_eq!(parsed["view"]["mounts"][1]["target"], "/tools/true");
    assert_eq!(parsed["state"], p.join("state").to_str().unwrap());
    assert_eq!(parsed["env_names"], serde_json::json!(["A", "B"]));
    assert_eq!(parsed["job_env_names"], serde_json::json!(["A", "B"]));
    fs::write(&add, "network='host'").unwrap();
    refused(call(), "duplicate policy setting network");
    fs::write(&add, "[env]\nA='duplicate'").unwrap();
    refused(call(), "duplicate policy setting env.A");
}

#[test]
fn jobs_only_get_variables_with_a_literal_value() {
    let d = test_dir();
    let p = d.path();
    let bin = p.join("bin");
    fs::create_dir(&bin).unwrap();
    for tool in ["sbatch", "squeue", "sacct", "scancel"] {
        std::os::unix::fs::symlink("/usr/bin/true", bin.join(tool)).unwrap();
    }
    fs::write(p.join("cache.toml"), "job_env=['CACHE']\n[env]\nCACHE='a'").unwrap();
    fs::write(p.join("more.toml"), "job_env=['MORE']\n[env]\nMORE='b'").unwrap();
    let slurm = format!("state='state'\n[slurm]\nbin_dir='{}'", bin.display());
    fs::write(p.join("slurm.toml"), slurm).unwrap();
    let plan = |args: &[&str]| {
        let mut command = cmd(p);
        command.env("CACHE", "from-host");
        command.args(["plan", "-w", "project", "-c", "cache.toml"]);
        command.args(args).output().unwrap()
    };
    // Several profiles add up.
    let out = plan(&["-c", "slurm.toml", "-c", "more.toml"]);
    let shown: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(shown["job_env_names"], serde_json::json!(["CACHE", "MORE"]));
    // The state would keep the value of a host variable in plain text.
    let host = plan(&["-c", "slurm.toml", "--env", "CACHE"]);
    refused(host, "use --set CACHE=VALUE");
    let literal = plan(&["-c", "slurm.toml", "--set", "CACHE=b"]);
    assert!(literal.status.success(), "{literal:?}");
    // Without Slurm there are no jobs, and the profile still works with --env.
    assert!(plan(&["--env", "CACHE"]).status.success());
}
