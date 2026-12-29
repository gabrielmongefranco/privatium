# Test fixtures for the privatium binary

`hello-git-archive.zip` is the `hello` example app as `git archive` writes a zip file,
made with this command from the repository root:

```sh
git archive --format=zip --prefix=hello/ -o crates/privatium/tests/fixtures/hello-git-archive.zip HEAD:apps/hello
```

Its files are deflated (method 8), it has an entry for each folder, and each entry has an
extended timestamp extra field, as zip files from most tools do. The test
`test_spec_cli_4_1_install_reads_a_compressed_zip` in `tests/cli.rs` installs it and
compares every file with `apps/hello`, so remake the zip file with the same command
whenever a file in `apps/hello` changes.
