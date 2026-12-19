"""New heterogeneous, deterministic local data catalog; no external services."""
import json,random
from compare import ROOT,ENC,serialize
rng=random.Random(20261216)
domains=["astronomy","botany","linguistics","museum","ocean","music","geology","architecture","calendar","food","materials","statistics"]
variants=[
 ("sum",{"type":"array","items":{"type":"number","minimum":-1000000,"maximum":1000000},"minItems":1,"maxItems":100}),
 ("join",{"type":"array","items":{"type":"string","minLength":0,"maxLength":80},"minItems":1,"maxItems":100}),
 ("count",{"type":"array","items":{"anyOf":[{"type":"boolean"},{"type":"null"},{"type":"string"}]},"maxItems":100}),
 ("identity",{"type":"object","properties":{"id":{"type":"string"},"active":{"type":"boolean"},"amount":{"type":"number"}},"required":["id","active"],"additionalProperties":False}),
]
tools=[]
while True:
 i=len(tools); domain=domains[i%len(domains)]; verb,value=variants[(i//len(domains))%len(variants)]
 label=f"{domain}-{i:05d}-{rng.randrange(100000,999999)}"
 properties={
 "values":value,
 "metadata":{"type":"object","properties":{"label":{"const":label},"locale":{"enum":["id-ID","ja-JP","en-US"]},"version":{"type":"integer","minimum":1,"maximum":100},"notes":{"type":["string","null"],"default":None,"description":"Catatan pengamatan; 日本語; café; emoji 🌱. Preserve exact wording and line breaks."}},"additionalProperties":False},
 "selection":{"oneOf":[{"type":"object","properties":{"mode":{"const":"range"},"start":{"type":"integer","minimum":0},"end":{"type":"integer","minimum":0}},"required":["mode","start","end"],"additionalProperties":False},{"type":"object","properties":{"mode":{"const":"all"}},"required":["mode"],"additionalProperties":False}]},
 "context":{"$ref":"#/$defs/context"},
 "flags":{"type":"array","items":{"enum":["reviewed","provisional","archived"]},"uniqueItems":True,"default":[]},
 "precision":{"type":"integer","minimum":0,"maximum":12,"default":6}}
 schema={"type":"object","description":f"Local {verb} transformation for {label}; no network or persistent state. Optional fields are annotations only.","properties":properties,"required":["values"],"additionalProperties":False,"$defs":{"context":{"type":"object","properties":{"source":{"type":"string","format":"uri-reference"},"date":{"type":"string","format":"date"},"attributes":{"type":"object","additionalProperties":{"type":["string","number","boolean","null"]}}},"required":["source"],"additionalProperties":False}}}
 desc=f"Perform {verb} on caller-provided {domain} observations for {label}. Return only the computed result. Preserve Unicode, null, empty collections and booleans when applicable. Tidak mengubah sumber data. Dataset annotations are optional and not used for the calculation."
 if i%101==0:desc+=" Detailed provenance: "+"Observations are supplied by the caller and are not fetched from another service. "*18+"End of description."
 tools.append({"name":f"{domain}.{verb}_{i:05d}","description":desc,"inputSchema":schema})
 if len(tools)%250==0:
  raw=serialize({"tools":tools}); n=len(ENC.encode_ordinary(raw))
  if n>=2_000_000:break
p=ROOT/"benchmarks/catalog-2m.json";p.write_text(raw)
print(json.dumps({"tools":len(tools),"tokens":n,"bytes":len(raw.encode()),"long_descriptions":sum(len(t["description"].encode())>1024 for t in tools)}))
