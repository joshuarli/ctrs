##! Build ctrs-init and construct the guest's uncompressed initramfs.

pure entry(ino: Int, name: Str, mode: Int, links: Int, major: Int, minor: Int, data: Bytes) -> Result[Bytes, Error] {
  let fields = [ino, mode, 0, 0, links, 0, data.len(), 0, 0, major, minor, name.byte_len() + 1, 0]
  var header = "070701"
  for value in fields {
    header += bytes.pack_be(value, 4)?.hex()
  }
  let named = bytes.concat([bytes.from_text(header + name), bytes.zero(1)?])
  let name_pad = (4 - named.len() % 4) % 4
  let data_pad = (4 - data.len() % 4) % 4
  bytes.concat([named, bytes.zero(name_pad)?, data, bytes.zero(data_pad)?])
}

pure initramfs(init: Bytes) -> Result[Bytes, Error] {
  let empty = bytes.zero(0)?
  let dirs = ["dev", "proc", "sys", "run", "tmp", "etc"]
  let entries: List[Bytes] = collect {
    for index in range(dirs.len()) {
      yield entry(index + 1, dirs[index], 0o040755, 2, 0, 0, empty)?
    }
    yield entry(7, "dev/console", 0o020600, 1, 5, 1, empty)?
    yield entry(8, "init", 0o100755, 1, 0, 0, init)?
    yield entry(1, "TRAILER!!!", 0, 1, 0, 0, empty)?
  }
  bytes.concat(entries)
}

proc pack(init: Path, output: Path) {
  let content = initramfs(init.read_bytes()?)?
  output.parent.mkdir()
  output.write(content)
  print f"{output} ({content.len() / 1024} KiB)"
}

cli main build(root: Path) {
  cd (root) {
    run cargo build --release -p ctrs-init --target aarch64-unknown-linux-musl
  }
  pack(fp"{root}/target/aarch64-unknown-linux-musl/release/ctrs-init", fp"{root}/guest/out/initramfs.cpio")
}

cli main pack(init: Path, output: Path) {
  pack(init, output)
}
