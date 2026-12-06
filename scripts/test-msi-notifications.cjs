// Runs actual embedded action bodies against an in-memory Automation boundary.
// No Windows registry, installer session, app or external process is invoked.
const {test}=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs');
const vm=require('node:vm');
const path=require('node:path');
const scriptPath=path.join(__dirname,'../frontend/src-tauri/windows/notification-registration.js');
const source=fs.readFileSync(scriptPath,'utf8');
// The sole syntax adaptation is JScript's COM indexed-property assignment,
// which ECMAScript/Node cannot parse. All action/registry logic is unchanged.
assert.equal((source.match(/Session\.Property\(name\)=value/g)||[]).length,1);
const executableSource=source.replace('Session.Property(name)=value','Session.SetProperty(name,value)');
const APP='software\\classes\\appusermodelid\\com.meetily.ai';
const COM='software\\classes\\clsid\\{710d84a8-3814-4d69-9eb0-3c349d931a14}';
function harness() {
  const keys=new Map(); let failAt=0,operations=0; const trace=[];
  const normalize=s=>s.toLowerCase();
  function ensure(key) {key=normalize(key); if(!keys.has(key)){const i=key.lastIndexOf('\\');if(i>=0)ensure(key.slice(0,i));keys.set(key,new Map());}return keys.get(key);}
  ensure(APP.slice(0,APP.lastIndexOf('\\')));ensure(COM.slice(0,COM.lastIndexOf('\\')));
  const sid='S-1-5-21-1-2-3-1000';
  function fromUserKey(key){assert.ok(key.startsWith(sid+'_Classes'));return 'software\\classes'+key.slice((sid+'_Classes').length);}
  function fault(){operations++;if(operations===failAt)throw Error('injected mutation failure');}
  const registry={Methods_:{Item(){return {InParameters:{SpawnInstance_(){return {};}}};}},ExecMethod_(method,args,flags,view){
    assert.equal(flags,0); assert.equal(view.__ProviderArchitecture,64); assert.equal(view.__RequiredArchitecture,true);
    assert.equal(args.hDefKey,0x80000003);const key=normalize(fromUserKey(args.sSubKeyName)), fields=keys.get(key);
    if(method==='CreateKey'){ensure(key);return {ReturnValue:0};}
    if(!fields)return {ReturnValue:2};
    if(method==='SetStringValue'){fields.set(normalize(args.sValueName),{value:args.sValue,type:1});trace.push(['write',key,args.sValueName]);fault();return {ReturnValue:0};}
    if(method==='DeleteKey'){assert.equal([...keys.keys()].some(k=>k.startsWith(key+'\\')),false);keys.delete(key);trace.push(['key-delete',key]);fault();return {ReturnValue:0};}
    if(method==='EnumKey'){const names=[...keys.keys()].filter(k=>k.startsWith(key+'\\')&&!k.slice(key.length+1).includes('\\')).map(k=>k.slice(key.length+1));return {ReturnValue:0,sNames:names.length?names:null};}
    if(method==='EnumValues'){// Real provider can omit the default from arrays.
      const values=[...fields].filter(([name])=>name!=='');return {ReturnValue:0,sNames:values.length?values.map(([n])=>n):null,Types:values.length?values.map(([,v])=>v.type):null};}
    if(method==='GetStringValue'){const item=fields.get(normalize(args.sValueName));if(!item)return {ReturnValue:1,sValue:null};return item.type===1?{ReturnValue:0,sValue:item.value}:{ReturnValue:13};}
    if(method==='DeleteValue'){const name=normalize(args.sValueName);if(!fields.has(name))return {ReturnValue:2};fields.delete(name);trace.push(['value-delete',key,name]);fault();return {ReturnValue:0};}
    throw Error('unexpected registry method '+method);
  }};
  const props={UserSID:sid,MEETILY_NOTIFICATION_EXE:'C:\\Program Files\\Meetily\\meetily.exe',ProductCode:'{NEW-PRODUCT}'};
  let deferred=false;
  const Session={Property(name){if(deferred)assert.equal(name,'CustomActionData','deferred action may only read captured CustomActionData');return props[name]||'';},SetProperty(name,value){assert.equal(deferred,false);props[name]=value;}};
  const context=vm.createContext({Session,ActiveXObject:function(name){assert.equal(name,"WbemScripting.SWbemNamedValueSet");this.Add=(key,value)=>{this[key]=value;};},GetObject(name){assert.match(name,/StdRegProv$/);return registry;},VBArray:function(a){this.toArray=()=>a;}});
  vm.runInContext(executableSource,context,{filename:scriptPath});
  const actionIds={InstallNotifications:'MeetilyInstallNotifications',RollbackInstallNotifications:'MeetilyRollbackInstallNotifications',UninstallNotifications:'MeetilyUninstallNotifications',RollbackUninstallNotifications:'MeetilyRollbackUninstallNotifications'};
  return {keys,props,trace,context,ensure,prepare(){deferred=false;context.PrepareNotifications();},run(action,data){deferred=true;props.CustomActionData=data===undefined?props[actionIds[action]]:data;return context[action]();},inject(at){operations=0;failAt=at;},snapshot(){return JSON.stringify([...keys].map(([k,v])=>[k,[...v].sort()]).sort());},put(key,name,value,type=1){ensure(key).set(normalize(name),{value,type});}};
}
function installed(){const h=harness();h.prepare();h.run('InstallNotifications');return h;}
test('fresh MSI writes quoted product route; default uses typed provider and source is deferred',()=>{
  const h=installed();assert.equal(h.keys.get(COM+'\\localserver32').get('').value,'"C:\\Program Files\\Meetily\\meetily.exe" --notification-com-server');
  const xml=fs.readFileSync(path.join(__dirname,'../frontend/src-tauri/windows/notifications.wxs'),'utf8');
  assert.match(xml,/SourceFile="\$\(sys.SOURCEFILEDIR\)notification-registration.js"/);
  assert.match(xml,/MeetilyInstallNotifications"[^>]*Execute="deferred"/);
  assert.match(xml,/MeetilyRollbackInstallNotifications"[^>]*Execute="rollback"/);
  assert.match(xml,/MeetilyInstallNotifications" After="WriteRegistryValues"/);
  assert.match(xml,/MeetilyRollbackInstallNotifications" Before="MeetilyInstallNotifications"/);
  assert.match(xml,/MeetilyUninstallNotifications" Before="RemoveFiles"/);
  assert.match(xml,/MeetilyRollbackUninstallNotifications" Before="MeetilyUninstallNotifications"/);
  assert.equal((xml.match(/Win64="\$\(var.MeetilyNotificationWin64\)"/g)||[]).length,7);
  assert.doesNotMatch(xml,/Execute="immediate"[^>]*(?:RegWrite|RegDelete)/);
});
test('every partial install write, including the first owner, rolls back to absent keys',()=>{
  for(let fault=1;fault<=9;fault++){const h=harness(),before=h.snapshot();h.prepare();h.inject(fault);assert.throws(()=>h.run('InstallNotifications'),/injected/);h.inject(0);h.run('RollbackInstallNotifications');assert.equal(h.snapshot(),before,'install operation '+fault);}
});
test('every partial uninstall mutation restores exact registration, with and without extra metadata',()=>{
  for(const extras of [false,true]){
    const seed=h=>{if(extras){h.put(COM+'\\localserver32','OtherOwner','keep');h.put(APP,'','default metadata');}};
    const probe=installed();seed(probe);probe.prepare();probe.inject(0);probe.run('UninstallNotifications');const count=probe.trace.filter(x=>x[0]!=='write').length;
    for(let fault=1;fault<=count;fault++){const h=installed();seed(h);const before=h.snapshot();h.prepare();h.inject(fault);assert.throws(()=>h.run('UninstallNotifications'),/injected/);h.inject(0);h.run('RollbackUninstallNotifications');assert.equal(h.snapshot(),before,'uninstall operation '+fault+' extras='+extras);}
  }
});
test('full uninstall and its rollback preserve all unrelated metadata/defaults/subkeys',()=>{
  const h=installed();h.put(COM+'\\localserver32','OtherOwner','keep');h.put(APP,'','default metadata');h.put(APP+'\\external','v','keep');const before=h.snapshot();h.prepare();h.run('UninstallNotifications');assert.equal(h.keys.get(COM+'\\localserver32').get('otherowner').value,'keep');assert.equal(h.keys.get(APP).get('').value,'default metadata');assert.ok(h.keys.has(APP+'\\external'));h.run('RollbackUninstallNotifications');assert.equal(h.snapshot(),before);
});
test('empty, foreign, ambiguous types and late foreign identities are never assigned',()=>{
  for(const seed of [h=>h.ensure(APP),h=>h.put(APP,'DisplayName','Foreign'),h=>h.put(APP,'MeetilyNotificationOwner','fake',2)]){const h=harness();seed(h);const before=h.snapshot();try{h.prepare();h.run('InstallNotifications');h.run('RollbackInstallNotifications');}catch(e){assert.match(e.message,/Ambiguous/);}assert.equal(h.snapshot(),before);}
  const h=harness();h.prepare();h.put(COM,'DisplayName','Foreign inserted after preparation');const before=h.snapshot();h.run('InstallNotifications');h.run('RollbackInstallNotifications');assert.equal(h.snapshot(),before);
});
test('existing current product no-op apply cannot be deleted by rollback',()=>{
  const h=installed(),before=h.snapshot();h.prepare();h.run('InstallNotifications');h.run('RollbackInstallNotifications');assert.equal(h.snapshot(),before);
});
test('older uninstall and interrupted rollback preserve a newer installation takeover',()=>{
  const h=installed();h.prepare();h.props.ProductCode='{NEWER-PRODUCT}';const newer=h.context.expected(h.props.MEETILY_NOTIFICATION_EXE,h.props.ProductCode);for(let i=0;i<newer.length;i++)h.put(h.context.FIELDS[i][0],h.context.FIELDS[i][1],newer[i]);const before=h.snapshot();h.run('UninstallNotifications');assert.equal(h.snapshot(),before);assert.throws(()=>h.run('RollbackUninstallNotifications'),/ownership changed/);assert.equal(h.snapshot(),before);
  const partial=harness();partial.prepare();partial.inject(1);assert.throws(()=>partial.run('InstallNotifications'));partial.inject(0);partial.put(COM,'MeetilyNotificationOwner','NEWER OWNER');const takeover=partial.snapshot();assert.throws(()=>partial.run('RollbackInstallNotifications'),/ownership changed/);assert.equal(partial.snapshot(),takeover);
});
test('early major upgrade uses real old uninstall/new install rollback bodies in Tauri sequence',()=>{
  const h=installed();const old=h.snapshot();h.prepare();const oldUninstall=h.props.MeetilyUninstallNotifications;
  h.props.ProductCode='{UPGRADE-PRODUCT}';h.prepare();
  // Preparation follows CostFinalize. Tauri2.11.1 removes the previous product
  // after InstallInitialize; the new deferred action is after InstallFiles.
  h.run('UninstallNotifications',oldUninstall);
  h.inject(1);assert.throws(()=>h.run('InstallNotifications'));h.inject(0);h.run('RollbackInstallNotifications');
  h.run('RollbackUninstallNotifications',oldUninstall);
  assert.equal(h.snapshot(),old);
});
test('rollback mutations that fail are reported, never silently treated as success',()=>{
  const install=harness();install.prepare();install.run('InstallNotifications');install.inject(1);assert.throws(()=>install.run('RollbackInstallNotifications'),/injected/);
  const uninstall=installed();uninstall.prepare();uninstall.run('UninstallNotifications');uninstall.inject(1);assert.throws(()=>uninstall.run('RollbackUninstallNotifications'),/injected/);
});
test('default REG_EXPAND_SZ and disabled rollback are refused rather than silently accepted',()=>{
  const h=installed();h.put(COM+'\\localserver32','','C:\\%UNTRUSTED%\\app.exe',2);const before=h.snapshot();assert.throws(()=>h.prepare(),/Ambiguous/);assert.equal(h.snapshot(),before);
  const disabled=harness();disabled.props.RollbackDisabled='1';assert.throws(()=>disabled.prepare(),/requires/);assert.equal(disabled.trace.length,0);
});

test('uninstall removes empty keys but preserves an explicit empty default',()=>{
  const h=installed();
  h.put(APP,'','');
  h.prepare();
  h.run('UninstallNotifications');
  assert.equal(h.keys.get(APP).get('').value,'');
  assert.equal(h.keys.has(COM),false);
  assert.equal(h.keys.has(COM+'\\localserver32'),false);
});

test('exact NSIS 0.4.1 registration migrates and rolls back after every interrupted write',()=>{
  for(let fault=0;fault<=9;fault++){
    const h=harness();
    const legacy=h.context.expected(h.props.MEETILY_NOTIFICATION_EXE,'nsis:0.4.1');
    legacy[0]=legacy[1]='Meetily.Notifications.v1';
    legacy[6]='Meetily';
    for(let i=0;i<legacy.length;i++)h.put(h.context.FIELDS[i][0],h.context.FIELDS[i][1],legacy[i]);
    const before=h.snapshot();
    h.prepare();
    h.inject(fault);
    if(fault)assert.throws(()=>h.run('InstallNotifications'),/injected/);
    else{
      h.run('InstallNotifications');
      assert.equal(h.keys.get(APP).get('meetilynotificationinstallation').value,h.props.ProductCode);
    }
    h.inject(0);
    h.run('RollbackInstallNotifications');
    assert.equal(h.snapshot(),before,'migration operation '+fault);
  }
});

test('a renamed MSI can prepare an exact prior registration for a related upgrade',()=>{
  const h=harness();
  const oldExe='C:\\Program Files\\meetily\\meetily.exe';
  const previous='{4AD38A85-15B2-45CE-AF6D-A6675140B1E0}';
  const values=h.context.expected(oldExe,previous);
  values[6]='Meetily';
  for(let i=0;i<values.length;i++)h.put(h.context.FIELDS[i][0],h.context.FIELDS[i][1],values[i]);
  h.props.MEETILY_NOTIFICATION_EXE='C:\\Program Files\\Meetily-agru\\meetily.exe';
  h.prepare();
  assert.equal(h.props.MeetilyInstallNotifications.split('|')[2],'0');
  h.props.WIX_UPGRADE_DETECTED=previous.toLowerCase();
  h.prepare();
  assert.equal(h.props.MeetilyInstallNotifications.split('|')[2],'1');

  h.put(APP,'DisplayName','Foreign replacement');
  h.prepare();
  assert.equal(h.props.MeetilyInstallNotifications.split('|')[2],'0');
});
