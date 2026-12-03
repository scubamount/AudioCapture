from pathlib import Path
import subprocess
import tempfile


source = Path(__file__).resolve().parents[1] / "src/native_controller/live_reading.rs"
with tempfile.TemporaryDirectory(prefix="follow-live-reading-") as directory:
    binary = Path(directory) / "live-reading-tests"
    subprocess.run(
        ["rustc", "--edition", "2024", "--test", str(source), "-o", str(binary)],
        check=True,
        timeout=120,
    )
    subprocess.run([str(binary)], check=True, timeout=120)
