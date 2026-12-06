// Embedded MSI JScript only. Preparation reads; deferred/rollback actions are
// paired by WiX. No process execution, arbitrary keys, or filesystem journal.
var APP = "Software\\Classes\\AppUserModelId\\com.meetily.ai";
var COM = "Software\\Classes\\CLSID\\{710D84A8-3814-4D69-9EB0-3C349D931A14}";
var CLSID = "{710D84A8-3814-4D69-9EB0-3C349D931A14}";
var PREFIX = "Meetily.Notifications.MSI.v1:";
var FIELDS = [[APP,"MeetilyNotificationOwner"],[COM,"MeetilyNotificationOwner"],
  [APP,"MeetilyNotificationExecutable"],[COM,"MeetilyNotificationExecutable"],
  [APP,"MeetilyNotificationInstallation"],[COM,"MeetilyNotificationInstallation"],
  [APP,"DisplayName"],[APP,"CustomActivator"],[COM+"\\LocalServer32",""]];
var userSid;
function setUserSid(sid) {
  if(!/^S-1-5-(?:[0-9]+-)+[0-9]+$/.test(sid)) throw new Error("Missing MSI installation user SID");
  userSid=sid;
}
function userClasses(key) {
  var prefix="Software\\Classes";
  if(key!==prefix && key.indexOf(prefix+"\\")!==0) throw new Error("Unexpected notification registry path");
  return userSid+"_Classes"+key.substr(prefix.length);
}
function provider() { return GetObject("winmgmts:{impersonationLevel=impersonate}!\\\\.\\root\\default:StdRegProv"); }
function registryCall(registry,method,args) {
  // MSI can host a deferred action in a different process than preparation.
  var view=new ActiveXObject("WbemScripting.SWbemNamedValueSet");
  view.Add("__ProviderArchitecture",64);
  view.Add("__RequiredArchitecture",true);
  return registry.ExecMethod_(method,args,0,view);
}
function enumerate(key, method, output) {
  var registry=provider(), args=registry.Methods_.Item(method).InParameters.SpawnInstance_();
  args.hDefKey=0x80000003; args.sSubKeyName=userClasses(key);
  var result=registryCall(registry,method,args);
  if(result.ReturnValue==2) return [];
  if(result.ReturnValue!=0) throw new Error("Cannot establish notification registry ownership");
  return result[output]==null ? [] : new VBArray(result[output]).toArray();
}
function exists(key) {
  var split=key.lastIndexOf("\\"), children=enumerate(key.substr(0,split),"EnumKey","sNames");
  for(var i=0;i<children.length;i++) if(children[i].toLowerCase()==key.substr(split+1).toLowerCase()) return true;
  return false;
}
function stringValue(key,name) {
  var registry=provider(), args=registry.Methods_.Item("GetStringValue").InParameters.SpawnInstance_();
  args.hDefKey=0x80000003; args.sSubKeyName=userClasses(key); args.sValueName=name;
  return registryCall(registry,"GetStringValue",args);
}
function defaultMissing(result) {
  // StdRegProv returns 1 with no value for an unset default in an existing
  // empty key, and 0 for an explicitly empty string.
  return result.ReturnValue==2 || (result.ReturnValue==1 && result.sValue==null);
}
function read(field) {
  if(field[1]==="") {
    var output=stringValue(field[0],"");
    if(defaultMissing(output)) return null;
    if(output.ReturnValue!=0) throw new Error("Ambiguous notification default value type/access");
    return output.sValue;
  }
  var registry=provider(), args=registry.Methods_.Item("EnumValues").InParameters.SpawnInstance_();
  args.hDefKey=0x80000003; args.sSubKeyName=userClasses(field[0]);
  var result=registryCall(registry,"EnumValues",args);
  if(result.ReturnValue==2) return null;
  if(result.ReturnValue!=0) throw new Error("Cannot read notification registry metadata");
  var names=result.sNames==null?[]:new VBArray(result.sNames).toArray();
  var types=result.Types==null?[]:new VBArray(result.Types).toArray();
  for(var i=0;i<names.length;i++) if(names[i].toLowerCase()==field[1].toLowerCase()) {
    if(types[i]!==1) throw new Error("Ambiguous notification registry value type");
    var value = stringValue(field[0],field[1]);
    if(value.ReturnValue!=0) throw new Error("Cannot read notification registry value");
    return value.sValue;
  }
  return null;
}
function values() { var result=[]; for(var i=0;i<FIELDS.length;i++) result.push(read(FIELDS[i])); return result; }
function expected(exe,id) { var owner=PREFIX+id+":"+exe; return [owner,owner,exe,exe,id,id,"Meetily-agru",CLSID,'"'+exe+'" --notification-com-server']; }
function equal(a,b) { for(var i=0;i<a.length;i++) if(a[i]!==b[i]) return false; return true; }
function managed(v,exe) {
  if(v[4]===null) return false;
  var image=expected(exe,v[4]);
  if(equal(v,image)) return true;
  image[6]="Meetily";
  return equal(v,image);
}
function relatedMsi(v,codes) {
  if(v[4]===null || v[2]===null) return false;
  var ids=codes.split(";");
  for(var i=0;i<ids.length;i++)
    if(ids[i].toLowerCase()===v[4].toLowerCase()) return managed(v,v[2]);
  return false;
}
function legacyNsis(v,exe) {
  if(v[4]!=="nsis:0.4.1") return false;
  var legacy=expected(exe,v[4]);
  legacy[0]=legacy[1]="Meetily.Notifications.v1";
  legacy[6]="Meetily";
  return equal(v,legacy);
}
function encode(value) { return value===null ? "-" : "+"+encodeURIComponent(value); }
function decode(value) { return value==="-" ? null : decodeURIComponent(value.substr(1)); }
function setProperty(name,value) { Session.Property(name)=value; } // JScript COM indexed-property setter.
function PrepareToastShortcut() {
  var database=Session.Database, installer=Session.Installer;
  var query=database.OpenView("SELECT `Shortcut_` FROM `MsiShortcutProperty` WHERE `PropertyKey` = ? AND `PropVariantValue` = ?");
  var search=installer.CreateRecord(2);
  search.StringData(1)="System.AppUserModel.ID";
  search.StringData(2)="com.meetily.ai";
  query.Execute(search);
  var shortcut=query.Fetch();
  if(shortcut===null || query.Fetch()!==null) {
    query.Close();
    throw new Error("Expected one Start Menu shortcut for Meetily notifications");
  }
  var shortcutId=shortcut.StringData(1);
  query.Close();
  var property=installer.CreateRecord(4);
  property.StringData(1)="MeetilyToastActivator";
  property.StringData(2)=shortcutId;
  property.StringData(3)="System.AppUserModel.ToastActivatorCLSID";
  property.StringData(4)=CLSID;
  var insert=database.OpenView("INSERT INTO `MsiShortcutProperty` (`MsiShortcutProperty`, `Shortcut_`, `PropertyKey`, `PropVariantValue`) VALUES (?, ?, ?, ?) TEMPORARY");
  insert.Execute(property);
  insert.Close();
  return 1;
}
function PrepareNotifications() {
  var exe=Session.Property("MEETILY_NOTIFICATION_EXE"), id=Session.Property("ProductCode");
  if(!exe || !id || Session.Property("RollbackDisabled")) throw new Error("Notification registration requires install identity and MSI rollback");
  setUserSid(Session.Property("UserSID"));
  var before=values(), absent=!exists(APP)&&!exists(COM);
  var allowed=absent||managed(before,exe)||legacyNsis(before,exe)||relatedMsi(before,Session.Property("WIX_UPGRADE_DETECTED")), data=[encode(exe),encode(id),allowed?"1":"0",absent?"1":"0",encode(userSid)];
  for(var i=0;i<before.length;i++) data.push(encode(before[i]));
  var serialized=data.join("|");
  var actions=["MeetilyInstallNotifications","MeetilyRollbackInstallNotifications","MeetilyUninstallNotifications","MeetilyRollbackUninstallNotifications"];
  for(var j=0;j<actions.length;j++) setProperty(actions[j],serialized);
  return 1;
}
function context() {
  var data=Session.Property("CustomActionData").split("|");
  if(data.length!==5+FIELDS.length) throw new Error("Invalid notification CustomActionData");
  setUserSid(decode(data[4]));
  var before=[]; for(var i=5;i<data.length;i++) before.push(decode(data[i]));
  return {exe:decode(data[0]),id:decode(data[1]),allowed:data[2]==="1",absent:data[3]==="1",before:before};
}
function mutate(method,key,name,value) {
  var registry=provider(), args=registry.Methods_.Item(method).InParameters.SpawnInstance_();
  args.hDefKey=0x80000003; args.sSubKeyName=userClasses(key);
  if(name!==undefined) args.sValueName=name;
  if(value!==undefined) args.sValue=value;
  var result=registryCall(registry,method,args);
  if(result.ReturnValue!=0) throw new Error("Cannot "+method+" for notification registration (code "+result.ReturnValue+")");
}
function write(index,value) {
  var field=FIELDS[index];
  if(!exists(field[0])) mutate("CreateKey",field[0]);
  mutate("SetStringValue",field[0],field[1],value);
}
function erase(index) {
  if(read(FIELDS[index])===null) return;
  var registry=provider(), args=registry.Methods_.Item("DeleteValue").InParameters.SpawnInstance_();
  args.hDefKey=0x80000003; args.sSubKeyName=userClasses(FIELDS[index][0]); args.sValueName=FIELDS[index][1];
  var result=registryCall(registry,"DeleteValue",args);
  if(result.ReturnValue!=0 && result.ReturnValue!=2) throw new Error("Cannot remove owned notification value");
}
function hasDefault(key) {
  // EnumValues can omit the default.
  return !defaultMissing(stringValue(key,""));
}
function removeEmptyKeys() {
  var keys=[COM+"\\LocalServer32",APP,COM];
  for(var i=0;i<keys.length;i++) if(exists(keys[i]) && enumerate(keys[i],"EnumKey","sNames").length===0 && enumerate(keys[i],"EnumValues","sNames").length===0 && !hasDefault(keys[i])) mutate("DeleteKey",keys[i]);
}
function InstallNotifications() {
  var c=context(); if(!c.allowed) return 1;
  // Recheck at execution, after early RemoveExistingProducts can remove the
  // previous MSI. A still-existing identity is never taken over.
  var legacy=legacyNsis(c.before,c.exe);
  if(legacy) {
    // Migrate only the exact, same-path NSIS registration captured by MSI.
    if(!equal(values(),c.before)) throw new Error("NSIS registration changed; retry installation");
  } else if(exists(APP)||exists(COM)) return 1;
  var next=expected(c.exe,c.id);
  // Unique executable+ProductCode owner is written first on each key, so even
  // interruption after the first write is attributable during rollback.
  for(var i=0;i<next.length;i++) write(i,next[i]);
  if(!equal(values(),next)) throw new Error("Cannot verify installed notification registration");
  return 1;
}
function RollbackInstallNotifications() {
  var c=context(); if(!c.allowed) return 1;
  var now=values(), next=expected(c.exe,c.id), touched=now[0]===next[0]||now[1]===next[1];
  if(equal(c.before,next)) return 1;
  if(!touched) return 1;
  if(legacyNsis(c.before,c.exe)) {
    for(var i=0;i<now.length;i++) if(now[i]!==c.before[i] && now[i]!==next[i])
      throw new Error("Install rollback ownership changed; registration preserved");
    for(var j=0;j<c.before.length;j++) if(now[j]!==c.before[j]) write(j,c.before[j]);
    return 1;
  }
  // Refuse a takeover, including a newer registration on just one key.
  for(var i=0;i<now.length;i++) if(now[i]!==null && now[i]!==next[i]) throw new Error("Install rollback ownership changed; registration preserved");
  // An older MSI's own transaction restores its old registration on rollback;
  // we undo only the values introduced by this action, never resurrect it.
  for(var j=FIELDS.length-1;j>=0;j--) erase(j);
  removeEmptyKeys(); return 1;
}
function UninstallNotifications() {
  var c=context(); if(!c.allowed || !equal(c.before,expected(c.exe,c.id))) return 1;
  if(!equal(values(),c.before)) return 1; // Ownership may change after planning.
  // Keep the owners until all other values have been removed.
  for(var i=FIELDS.length-1;i>=0;i--) erase(i);
  removeEmptyKeys(); return 1;
}
function RollbackUninstallNotifications() {
  var c=context(); if(!c.allowed || !equal(c.before,expected(c.exe,c.id))) return 1;
  var now=values();
  for(var i=0;i<now.length;i++) if(now[i]!==null && now[i]!==c.before[i]) throw new Error("Uninstall rollback ownership changed; registration preserved");
  // Restore exactly the known pre-uninstall values. Extra values/subkeys were
  // never deleted. Failures propagate to MSI instead of claiming rollback.
  for(var j=0;j<c.before.length;j++) if(now[j]!==c.before[j]) write(j,c.before[j]);
  return 1;
}
