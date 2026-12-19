"""Real Go source ZIP build, streamed installation, and lazy MCP routing regression."""
import hashlib
import json
import os
import subprocess
import tempfile
import zipfile
from pathlib import Path

from install_http import CLI,GATEWAY,Session,free_port,wait

MAIN=r'''
package main
import ("bufio"; "encoding/json"; "os")
type obj = map[string]any
func main() {
  r := bufio.NewScanner(os.Stdin)
  w := json.NewEncoder(os.Stdout)
  for r.Scan() {
    var req obj
    if json.Unmarshal(r.Bytes(), &req) != nil {continue}
    id, ok := req["id"]; if !ok {continue}
    var v obj
    switch req["method"] {
    case "initialize":
      v = obj{"protocolVersion":req["params"].(map[string]any)["protocolVersion"],"serverInfo":obj{"name":"go-test","version":"1"},"capabilities":obj{"tools":obj{},"resources":obj{}}}
    case "tools/list":
      v = obj{"tools":[]obj{{"name":"math.add","inputSchema":obj{"type":"object","properties":obj{"a":obj{"type":"integer"},"b":obj{"type":"integer"}}}}}}
    case "tools/call":
      a := req["params"].(map[string]any)["arguments"].(map[string]any)
      v = obj{"content":[]obj{}, "structuredContent":obj{"sum":a["a"].(float64)+a["b"].(float64)}}
    case "resources/list":
      v = obj{"resources":[]obj{{"name":"data","uri":"file:///fixture/data"}}}
    case "resources/read":
      v = obj{"contents":[]obj{{"uri":"file:///fixture/data","text":"exact-data-🌱"}}}
    }
    _ = w.Encode(obj{"jsonrpc":"2.0","id":id,"result":v})
  }
}
'''

def test():
    with tempfile.TemporaryDirectory(prefix="universal-go-zip-") as temp:
        root=Path(temp)
        state=root/"state"
        archive=root/"go-test.zip"
        with zipfile.ZipFile(archive,"w") as out:
            out.writestr("go-test/go.mod","module example.invalid/go-test\n\ngo 1.26\n")
            out.writestr("go-test/cmd/gofixture/main.go",MAIN)
        cli=[str(CLI),"--home",str(state)]
        port=free_port()
        subprocess.run([*cli,"setup","--port",port,"--binary",str(GATEWAY)],check=True)
        try:
            url=f"http://127.0.0.1:{port}/mcp"
            session=Session(url,(state/"client.token").read_text().strip())
            data=archive.read_bytes()
            digest=hashlib.sha256(data).hexdigest()
            command=[*cli,"plugin","install","--archive-stdin","--idle-secs","1"]
            subprocess.run([*command,"--inspect"],input=data,check=True,timeout=10)
            subprocess.run([*command,"--yes","--expect-sha256",digest],input=data,check=True,timeout=180)
            wait(lambda:session.call("search",{"query":""})["servers"]==1,"missing Go backend")
            code="async () => {const data = await alewo.readResource('gofixture','file:///fixture/data');const sum = await alewo.callTool('gofixture','math.add',{a:19,b:23});return {data,sum};}"
            result=session.call("execute",{"code":code})
            assert result == {"data":"exact-data-🌱","sum":{"sum":42}}, result
            subprocess.run([*cli,"plugin","disable","gofixture"],check=True)
            wait(lambda:session.call("search",{"query":""})["servers"]==0,"still enabled")
            subprocess.run([*cli,"plugin","uninstall","gofixture"],check=True)
            print(json.dumps({"go_source_archive":True,"stdin_transfer":True,"tool_result":result},ensure_ascii=False))
        finally:
            subprocess.run([*cli,"stop"],check=True,timeout=15)


if __name__ == "__main__":
    test()
