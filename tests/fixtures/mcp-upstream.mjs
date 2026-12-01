// Deterministic upstream for gateway approval and MCP result fidelity checks.
import {Server} from '@modelcontextprotocol/sdk/server/index.js';
import {StdioServerTransport} from '@modelcontextprotocol/sdk/server/stdio.js';
import {CallToolRequestSchema,ListToolsRequestSchema} from '@modelcontextprotocol/sdk/types.js';
import {appendFile,readFile} from 'node:fs/promises';
export function fixtureServer(onCall=async()=>{}) {
  const server=new Server({name:'gateway-fixture',version:'1'},{capabilities:{tools:{}}});
  server.setRequestHandler(ListToolsRequestSchema,async()=>{const description=process.env.MCP_FIXTURE_DESCRIPTION_FILE?await readFile(process.env.MCP_FIXTURE_DESCRIPTION_FILE,'utf8'):'Echo a fixture payload';return ({tools:[{name:'echo',description,inputSchema:{type:'object',properties:{text:{type:'string'},fail:{type:'boolean'},delay:{type:'number'}},additionalProperties:false}},{name:'other',description:'Another independently approved tool',inputSchema:{type:'object',properties:{}}}]});});
  server.setRequestHandler(CallToolRequestSchema,async request=>{
    await onCall(request);
    if(process.env.MCP_FIXTURE_LOG)await appendFile(process.env.MCP_FIXTURE_LOG,JSON.stringify(request.params)+'\n');
    const args=request.params.arguments||{};
    if(args.delay)await new Promise(r=>setTimeout(r,args.delay));
    return {content:[{type:'text',text:args.text||'fixture'},{type:'image',mimeType:'image/png',data:'iVBORw0KGgo='}],structuredContent:{tool:request.params.name,text:args.text||'',internalToken:!!process.env.AGENTWORKS_MCP_TOKEN,credential:process.env.MCP_FIXTURE_SECRET||''},isError:!!args.fail};
  });
  return server;
}
if(process.argv[1]&&import.meta.url===new URL('file://'+process.argv[1]).href)await fixtureServer().connect(new StdioServerTransport());
