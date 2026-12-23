use anyhow::{Context as _, Result};
use opendal::{Operator, Scheme};
use std::collections::HashMap;

const SCHEME_KEY: &str = "scheme";
const SECTION_NAME: &str = "lfs-dal";
const CONFIG_FILE: &str = ".lfsdalconfig";

use std::path::{Path, PathBuf};

fn resolve_path(base: &Path, value: &str) -> Result<PathBuf> {
    let value = value.trim_end_matches(['\r', '\n']);
    anyhow::ensure!(
        !value.is_empty() && !value.contains(['\r', '\n', '\0']),
        "invalid git directory record"
    );
    Ok(base.join(value))
}

fn common_git_dir() -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    let marker = cwd.join(".git");
    if marker.is_dir() {
        return Ok(marker.canonicalize()?);
    }
    let marker_text = std::fs::read_to_string(&marker)?;
    let gitdir = resolve_path(
        &cwd,
        marker_text
            .strip_prefix("gitdir: ")
            .context("invalid gitdir marker")?,
    )?
    .canonicalize()?;
    let common = gitdir.join("commondir");
    if !common.exists() {
        return Ok(gitdir);
    }
    let common_dir = resolve_path(&gitdir, &std::fs::read_to_string(common)?)?.canonicalize()?;
    anyhow::ensure!(
        gitdir.starts_with(common_dir.join("worktrees")),
        "unexpected worktree directory relationship"
    );
    Ok(common_dir)
}

pub fn remote_operator() -> Result<(Operator, PathBuf)> {
    let common = common_git_dir()?;
    let map0 = if Path::new(CONFIG_FILE).exists() {
        get_map(&gix_config::File::from_path_no_includes(
            CONFIG_FILE.into(),
            gix_config::Source::Local,
        )?)
    } else {
        HashMap::new()
    };
    let map1 = get_map(&gix_config::File::from_path_no_includes(
        common.join("config"), gix_config::Source::Local,
    )?);
    let map: HashMap<String, String> = map0.clone().into_iter().chain(map1.clone()).collect();
    if map.get(SCHEME_KEY).map(String::as_str) == Some("gdrive") {
        let config = gdrive_config(&map0, &map1, std::env::var("LFS_DAL_GOOGLE_DRIVE_ACCESS_TOKEN").ok())?;
        let op = Operator::via_map(Scheme::Gdrive, config)
            .map_err(|_| anyhow::anyhow!("Could not configure authorized Google Drive storage"))?;
        return Ok((op, common.join("lfs").join("tmp")));
    }

    let scheme_str = map
        .get(SCHEME_KEY)
        .with_context(|| format!("{} not found", SCHEME_KEY))?;
    let scheme = Scheme::enabled()
        .into_iter()
        .find(|s| &s.to_string() == scheme_str)
        .with_context(|| format!("invalid scheme {}", scheme_str))?;

    Ok((
        Operator::via_map(scheme, map)?,
        common.join("lfs").join("tmp"),
    ))
}

fn get_map(f: &gix_config::File) -> HashMap<String, String> {
    let section = f.section_by_key(SECTION_NAME.into());
    if section.is_err() {
        return HashMap::new();
    }
    let section = section.unwrap();
    section
        .value_names()
        .map(|k| {
            (
                k.to_string().replace('-', "_"),
                section.value(k).unwrap().to_string(),
            )
        })
        .collect()
}

// Drive configuration is opt-in, local to the Git repository, and never
// sourced from committed settings. The caller supplies its own OAuth token.
fn gdrive_config(
    repo: &HashMap<String, String>,
    local: &HashMap<String, String>,
    token: Option<String>,
) -> Result<HashMap<String, String>> {
    anyhow::ensure!(repo.is_empty(), "Google Drive refuses repository-controlled settings");
    anyhow::ensure!(
        local.len() == 3
            && local.get("scheme").map(String::as_str) == Some("gdrive")
            && local.get("drive_enabled").map(String::as_str) == Some("true"),
        "Google Drive requires explicit local-only enablement"
    );
    let root = local.get("root").context("Google Drive requires a local storage root")?;
    anyhow::ensure!(
        root.starts_with('/')
            && root.len() > 1
            && !root.contains(['\\', '\r', '\n', '\0'])
            && root[1..].split('/').all(|s| !s.is_empty() && s != "." && s != ".." && s.trim() == s),
        "Google Drive requires an absolute, non-root, unambiguous storage folder"
    );
    let token = token.filter(|v| !v.is_empty() && !v.chars().any(char::is_whitespace)
        && !v.contains('\0')).context("Google Drive requires a privately authorized temporary access token")?;
    Ok(HashMap::from([
        ("root".to_string(), root.clone()),
        ("access_token".to_string(), token),
    ]))
}

#[cfg(test)]
mod drive_config_tests {
    use super::*;
    fn local() -> HashMap<String,String> {
        HashMap::from([("scheme".into(),"gdrive".into()),
            ("root".into(),"/example-lfs".into()),("drive_enabled".into(),"true".into())])
    }
    #[test] fn permits_owner_selected_local_drive_folder() {
        for folder in ["/example-lfs", "/team/objects", "/folder name"] {
            let mut cfg=local();
            cfg.insert("root".into(),folder.into());
            let map=gdrive_config(&HashMap::new(),&cfg,Some("generated-sentinel".into())).unwrap();
            assert_eq!(map.get("root").unwrap(),folder);
            assert_eq!(map.get("access_token").unwrap(),"generated-sentinel");
            assert_eq!(map.len(),2);
        }
    }
    #[test] fn denies_repo_settings_missing_auth_and_unsafe_roots() {
        let mut repo=HashMap::new(); repo.insert("root".into(),"/other".into());
        assert!(gdrive_config(&repo,&local(),Some("sentinel".into())).is_err());
        assert!(gdrive_config(&HashMap::new(),&local(),None).is_err());
        assert!(gdrive_config(&HashMap::new(),&local(),Some("bad token".into())).is_err());
        for root in ["/","relative","/a/../b","/a//b","/a/./b","/a/","/ leading","/a\\\\b"] {
            let mut cfg=local(); cfg.insert("root".into(),root.into());
            assert!(gdrive_config(&HashMap::new(),&cfg,Some("sentinel".into())).is_err());
        }
        let mut cfg=local(); cfg.insert("refresh_token".into(),"fake".into());
        assert!(gdrive_config(&HashMap::new(),&cfg,Some("sentinel".into())).is_err());
    }
}
