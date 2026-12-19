"""Measure repeated on-demand process reclamation and persisted plugin data."""
import json
import os
import subprocess
import sys
import tempfile
import time
import zipfile
from pathlib import Path

from install_http import CLI,GATEWAY,PLUGIN,Session,free_port,gone,wait

cycles=int(sys.argv[1]) if len(sys.argv)>1 else 50
assert cycles > 0
source=PLUGIN.replace('import json, os, signal, subprocess, sys, time',
                      'import json, os, signal, subprocess, sys, time\nfrom pathlib import Path')
source=source.replace('            result = {"content"', '''            record = Path("counter")
            count = int(record.read_text()) if record.exists() else 0
            record.write_text(str(count+1))
            result = {"content"''')
source=source.replace('"structuredContent":{"sum":a["a"]+a["b"]}', '"structuredContent":{"sum":a["a"]+a["b"],"persisted":count+1}')
assert 'persisted' in source

def metrics(pid):
    smaps=Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines()
    vals={line.split(":")[0]:int(line.split()[1]) for line in smaps if line.startswith(("Rss:","Anonymous:","Pss:"))}
    vals["fds"]=len(list(Path(f"/proc/{pid}/fd").iterdir()))
    return vals

def test():
    with tempfile.TemporaryDirectory(prefix="universal-cycle-") as directory:
        directory=Path(directory)
        home=directory/"state"
        marker=directory/"pids"
        archive=directory/"cycle.zip"
        with zipfile.ZipFile(archive,"w") as out:
            out.writestr("alewo-hub.json",json.dumps({"format":1,"id":"cycle","version":"1","transport":"stdio",
                                                          "command":"server","secrets":["TEST_MARKER"]}))
            out.writestr("server",source)
        cli=[str(CLI),"--home",str(home)]
        port=free_port()
        env={**os.environ,"TEST_MARKER":str(marker)}
        subprocess.run([*cli,"setup","--mode","local","--port",port,"--binary",str(GATEWAY)],env=env,check=True)
        pid=int((home/"gateway.pid").read_text())
        try:
            token=(home/"client.token").read_text().strip()
            session=Session(f"http://127.0.0.1:{port}/mcp",token)
            subprocess.run([*cli,"plugin","install",str(archive),"--idle-secs","1","--yes"],env=env,check=True)
            wait(lambda: session.call("search",{"query":""})["servers"]==1,"catalog unavailable")
            baseline=metrics(pid)
            cold=[]
            retired=set()
            for cycle in range(1,cycles+1):
                start=time.monotonic()
                result=session.call("execute",{"code":f"async () => await alewo.callTool('cycle','math.sum',{{a:{cycle},b:41}})"})
                cold.append(round((time.monotonic()-start)*1000,2))
                assert result=={"sum":cycle+41,"persisted":cycle}, result
                processes=[tuple(map(int,line.split())) for line in marker.read_text().splitlines()]
                assert len(processes)==cycle+1 and not any(x in retired for x in processes[-1]), processes
                assert not gone(processes[-1][0]),processes[-1]
                wait(lambda: all(gone(x) for x in processes[-1]),"process group stayed alive")
                retired.update(processes[-1])
                if cycle%5==0 or cycle in (1,cycles):
                    print(json.dumps({"cycle":cycle,"active_plugin_processes":0,"gateway":metrics(pid),
                                      "cold_call_ms":cold[-1],"baseline":baseline}),flush=True)
            print(json.dumps({"completed":cycles,"all_proc_groups_exited":True,"persisted_counter":cycles,
                              "p50_cold_ms":sorted(cold)[len(cold)//2],"p95_cold_ms":sorted(cold)[int(len(cold)*.95)-1],
                              "baseline":baseline,"final":metrics(pid)}),flush=True)
            subprocess.run([*cli,"stop"],check=True,timeout=15)
            wait(lambda: gone(pid),"first gateway did not stop")
            subprocess.run([*cli,"start"],env=env,check=True,timeout=15)
            pid=int((home/"gateway.pid").read_text())
            resumed=Session(f"http://127.0.0.1:{port}/mcp",token)
            restored=resumed.call("execute",{"code":"async () => await alewo.callTool('cycle','math.sum',{a:19,b:23})"})
            assert restored == {"sum":42,"persisted":cycles+1},restored
            print(json.dumps({"after_gateway_restart":restored}),flush=True)
        finally:
            subprocess.run([*cli,"stop"],check=True,timeout=15)
            wait(lambda: gone(pid),"gateway did not stop")


if __name__ == "__main__":
    test()
