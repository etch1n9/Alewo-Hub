"""Local read-only fixture using a new heterogeneous catalog."""
import json,sys
from pathlib import Path
tools=json.loads(Path(sys.argv[1]).read_text())["tools"]
names={t["name"] for t in tools}
for line in sys.stdin:
    req=json.loads(line)
    if "id" not in req:continue
    method=req["method"];p=req.get("params") or {}
    try:
        if method=="initialize":
            result={"protocolVersion":p["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"catalog2","version":"1"}}
        elif method=="tools/list":
            offset=int(p.get("cursor") or 0)
            result={"tools":tools[offset:offset+100]}
            if offset+100<len(tools):result["nextCursor"]=str(offset+100)
        elif method=="tools/call":
            name=p["name"];assert name in names
            v=p["arguments"]["values"];kind=name.split(".")[1].split("_")[0]
            result={"content":[{"type":"text","text":json.dumps({"result":{"sum":lambda:sum(v),"join":lambda:"|".join(v),"count":lambda:len(v),"identity":lambda:v}[kind]()},ensure_ascii=False)}]}
        elif method=="resources/list":result={"resources":[]}
        elif method=="ping":result={}
        else:raise ValueError("unsupported")
        response={"jsonrpc":"2.0","id":req["id"],"result":result}
    except Exception as e:response={"jsonrpc":"2.0","id":req["id"],"error":{"code":-32602,"message":str(e)}}
    print(json.dumps(response,ensure_ascii=False,separators=(",",":")),flush=True)
