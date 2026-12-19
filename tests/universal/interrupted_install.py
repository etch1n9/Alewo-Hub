"""Recover the staged ZIP data left by an operator process interrupted by SIGKILL."""
import os
from pathlib import Path
import pty
import selectors
import subprocess
import tempfile
import time
import zipfile

from install_http import CLI, GATEWAY, PLUGIN, free_port, gone, wait

def test():
    with tempfile.TemporaryDirectory(prefix="universal-interrupted-") as temp:
        temp=Path(temp)
        home=temp/"state"
        cli=[str(CLI),"--home",str(home)]
        subprocess.run([*cli,"setup","--mode","local","--port",free_port(),"--binary",str(GATEWAY)],check=True)
        try:
            archive=temp/"fixture.zip"
            with zipfile.ZipFile(archive,"w") as z:
                z.writestr("alewo-hub.json",'{"format":1,"id":"interrupted","version":"1","transport":"stdio","command":"server"}')
                z.writestr("server",PLUGIN)
                z.writestr("test-data",b"z"*4*1024*1024)
            terminal,slave=pty.openpty()
            proc=subprocess.Popen([*cli,"plugin","install",str(archive)],stdin=slave,stdout=slave,stderr=slave)
            os.close(slave)
            try:
                data=b""
                with selectors.DefaultSelector() as sel:
                    sel.register(terminal,selectors.EVENT_READ)
                    until=time.monotonic()+8
                    while b"Build and start this package" not in data and time.monotonic()<until:
                        if sel.select(.5): data+=os.read(terminal,32768)
                assert b"Build and start this package" in data, data
                proc.kill()
                assert proc.wait()==-9
            finally:
                os.close(terminal)
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
            packages=home/"plugins/packages"
            stale=list(packages.iterdir())
            assert len(stale)==1
            original_bytes=sum(x.stat().st_size for x in stale[0].rglob("*") if x.is_file())
            subprocess.run([*cli,"plugin","list"],check=True)
            remaining=list(packages.iterdir())
            print({"phase":"interrupted_after_extract","bytes_before_recovery":original_bytes,
                   "retained_package_folders":len(remaining)})
            assert not remaining, remaining

            upload = subprocess.Popen([*cli, "plugin", "install", "--archive-stdin", "--inspect"],
                                      stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            try:
                upload.stdin.write(b"z" * 131072)
                upload.stdin.flush()
                def received():
                    files = list(home.glob("alewo-hub-upload-*/upload.zip"))
                    return len(files) == 1 and files[0].stat().st_size >= 65536
                wait(received, "remote upload did not stage bytes")
                upload.kill()
                assert upload.wait() == -9
            finally:
                upload.stdin.close()
                if upload.poll() is None:
                    upload.kill()
                    upload.wait()
            subprocess.run([*cli, "plugin", "list"], check=True)
            leftovers = list(home.glob("alewo-hub-upload-*"))
            print({"phase":"interrupted_while_receiving","retained_upload_folders":len(leftovers)})
            assert not leftovers, leftovers
            marker = temp / "probe-pids"
            release = temp / "release-probe"
            waiting_plugin = PLUGIN.replace(
                "try:\n    for line in sys.stdin:",
                f"try:\n    while not os.path.isfile({str(release)!r}): time.sleep(.05)\n    for line in sys.stdin:",
                1,
            )
            with zipfile.ZipFile(archive, "w") as z:
                z.writestr("alewo-hub.json",
                           '{"format":1,"id":"probe","version":"1","transport":"stdio","command":"server",'
                           '"secrets":["TEST_MARKER"]}')
                z.writestr("server", waiting_plugin)
            probe = subprocess.Popen([*cli, "plugin", "install", str(archive), "--yes"],
                                     env={**os.environ, "TEST_MARKER": str(marker)},
                                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            try:
                wait(lambda: marker.is_file() and marker.stat().st_size > 0, "probe did not start")
                running = tuple(map(int, marker.read_text().split()))
                probe.kill()
                assert probe.wait() == -9
                subprocess.run([*cli, "plugin", "list"], check=True)
                assert len(list(packages.iterdir())) == 1 and all(not gone(pid) for pid in running)
                release.touch()
                wait(lambda: all(gone(pid) for pid in running), "interrupted discovery did not release processes")
                def clean():
                    subprocess.run([*cli, "plugin", "list"], check=True, stdout=subprocess.DEVNULL,
                                   stderr=subprocess.DEVNULL)
                    return not list(packages.iterdir())
                wait(clean, "stopped probe package was retained")
                print({"phase":"interrupted_during_probe","running_probe_preserved":True,"retained_package_folders":0})
            finally:
                release.touch()
                if probe.poll() is None:
                    probe.kill()
                    probe.wait()
        finally:
            subprocess.run([*cli,"stop"],check=True)


if __name__ == "__main__":
    test()
