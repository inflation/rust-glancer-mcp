"""Place the probe in a disposable copy of the upstream v0.5.2 source tree."""

from pathlib import Path
import shutil
import sys

here = Path(__file__).resolve().parent
engine = Path(sys.argv[1]).resolve() / "crates/lsp/engine"
examples = engine / "examples"
support = examples / "bridge_support"
support.mkdir(parents=True, exist_ok=True)
for name in ("unix.rs", "ipc.rs", "host.rs", "request.rs"):
    shutil.copyfile(here.parents[1] / "src" / name, support / name)
shutil.copyfile(here / "probe.rs", examples / "direct_probe.rs")
manifest = engine / "Cargo.toml"
text = manifest.read_text()
if "signal-hook = " not in text:
    text = text.replace(
        "[dev-dependencies]", '[dev-dependencies]\nlibc = "0.2"\nsignal-hook = "0.3"'
    )
if "socket2 = " not in text:
    text = text.replace("[dev-dependencies]", '[dev-dependencies]\nsocket2 = "0.6"')
if "mimalloc.workspace" not in text:
    text = text.replace(
        "[dev-dependencies]",
        '[dev-dependencies]\nmimalloc.workspace = true\nlibmimalloc-sys = { workspace = true, features = ["extended"] }',
    )
    text += (
        '\n[features]\nmimalloc = []\nmimalloc-stats = ["mimalloc"]\njemalloc = []\n'
    )
manifest.write_text(text)
