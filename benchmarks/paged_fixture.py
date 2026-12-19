"""Read-only synthetic MCP catalog generated on demand, no persistent catalog files."""
import json,sys
from pathlib import Path
base=json.loads(Path(sys.argv[1]).read_text())["tools"]
shards=int(sys.argv[2]);size=int(sys.argv[3]);total=len(base)*shards
def tool(index):
    shard,leaf=divmod(index,len(base))
    source=base[leaf]
    return dict(source,name=f"s{shard:05d}_{source['name']}")
for line in sys.stdin:
    request=json.loads(line)
    if "id" not in request:continue
    method=request["method"];args=request.get("params") or {}
    try:
        if method=="initialize":
            result={"protocolVersion":args["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"paged-data","version":"1"}}
        elif method=="tools/list":
            offset=int(args.get("cursor") or 0)
            if not 0<=offset<total:raise ValueError("invalid cursor")
            end=min(total,offset+size)
            result={"tools":[tool(i) for i in range(offset,end)]}
            if end<total:result["nextCursor"]=str(end)
        elif method=="resources/list":result={"resources":[]}
        elif method=="ping":result={}
        else:raise ValueError("read-only catalog fixture")
        reply={"jsonrpc":"2.0","id":request["id"],"result":result}
    except Exception as error:reply={"jsonrpc":"2.0","id":request["id"],"error":{"code":-32602,"message":str(error)}}
    print(json.dumps(reply,ensure_ascii=False,separators=(",",":")),flush=True)
