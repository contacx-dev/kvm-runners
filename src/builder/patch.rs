//! Patches the upstream templates. Every patch asserts what it expects to find,
//! and fails with the file's name if it finds something else.

use anyhow::{Result, bail};

/// Adds our provisioners at the end of the build block, which has to be the last
/// thing in the file.
pub(super) fn append_provisioners(file: &str, build: &str, provisioners: &str) -> Result<String> {
    let blocks = build
        .lines()
        .filter(|line| line.trim_end() == "build {")
        .count();
    if blocks != 1 {
        bail!("{file}: expected one `build {{` line, but found {blocks}");
    }
    let Some(body) = build.trim_end().strip_suffix("\n}") else {
        bail!("{file}: expected the build block's closing brace at the end of the file");
    };
    Ok(format!(
        "{}\n{}}}\n",
        body.trim_end(),
        provisioners.trim_end().to_owned() + "\n"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provisioners_go_to_the_end_of_the_build_block() {
        let build = "locals {\n}\n\nbuild {\n  provisioner \"a\" {\n  }\n\n}\n\n";
        assert_eq!(
            append_provisioners("f", build, "\n  provisioner \"b\" {\n  }\n").unwrap(),
            "locals {\n}\n\nbuild {\n  provisioner \"a\" {\n  }\n\n  provisioner \"b\" {\n  }\n}\n"
        );
    }

    #[test]
    fn unexpected_files_are_refused() {
        for build in [
            "locals {\n}\n",
            "build {\n}\nbuild {\n}\n",
            "build {\n}\n# the end\n",
        ] {
            let err = append_provisioners("build.x.pkr.hcl", build, "").unwrap_err();
            assert!(
                err.to_string().starts_with("build.x.pkr.hcl: expected"),
                "{err}"
            );
        }
    }
}
