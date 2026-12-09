## Summary

<!-- Describe what this PR changes and why. -->

## Type of Change

- [ ] Bug fix
- [ ] New feature / Phase roadmap item
- [ ] Performance or pipeline improvement
- [ ] Documentation / translations / CI

## Safety & Verification Checklist

- [ ] All automated tests use temporary files only (never real block devices).
- [ ] `cargo test --manifest-path rust/oxiflash-core/Cargo.toml` passes.
- [ ] `cargo clippy --manifest-path rust/oxiflash-core/Cargo.toml --all-targets -- -D warnings` passes cleanly.
- [ ] `PATH=/usr/sbin:/usr/bin:/sbin:/bin /usr/bin/python3 -B -m unittest discover -s tests -v` passes cleanly.
- [ ] `sh packaging/build-deb.sh` builds `dist/oxiflash_*_amd64.deb` with `/usr/lib/oxiflash/oxiflash-core` and `SHA256SUMS.txt`.
- [ ] New source files include GPLv3+ (`GPL-3.0-or-later`) license headers.
