param(
  [Parameter(Mandatory=$true)][string]$TestExecutable,
  [Parameter(Mandatory=$true)][string]$LogPath,
  [string]$ManifestPath,
  [ValidateCount(1,29)]
  [ValidateSet('autorec24','audio::farewell::tests','audio::farewell::mapping_tests','autorec_package_regression','autorec22','audio::farewell::','audio::pipeline::farewell_mapping_tests','audio::recording_session::farewell_tests','audio::recording_manager::gesture_start_cleanup_tests','audio::recording_commands::live_command_tests::gesture_explicit_fallback_retains_actual_device_notification_decision','audio::recording_commands::live_command_tests::gesture_preparation_rechecks_authority_before_capture_without_capture','microphone_gesture::tests','audio::devices::configuration::microphone_gesture_resolver_tests','audio::recording_commands::live_command_tests::hotkey_checked_stop_rejects_rebound_epoch_before_touching_capture','audio::recording_commands::live_command_tests::stale_expected_stop_keeps_current_manager_untouched','audio::recording_commands::live_command_tests::actual_stop_timeout_retains_operation_rejects_both_starts_and_retry_saves_final_segment','hotkeys::tests','database::repositories::transcript::tests','database::repositories::recording_discard::tests','audio::recording_discard::tests','audio::device_monitor::tests::discard_','audio::recording_commands::live_command_tests::discard_','audio::recording_session::tests','notifications::actions::tests','notifications::activation::tests','notifications::windows::tests','notifications::manager::tests','notifications::settings::tests','audio::recording_commands::live_command_tests::actual_ack_requires_matching_committed_meeting_before_releasing_session')]
  [string[]]$Filters=@('database::repositories::transcript::tests')
)
$ErrorActionPreference='Stop'
$originalHash=(Get-FileHash -LiteralPath $TestExecutable -Algorithm SHA256).Hash
$temporary=Join-Path ([IO.Path]::GetTempPath()) ('autorec-tests-'+[guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory $temporary | Out-Null
$failed=$false
try {
  $copy=Join-Path $temporary 'synthetic-tests.exe'
  $manifest=Join-Path $temporary 'tests.manifest'
  Copy-Item -LiteralPath $TestExecutable -Destination $copy
  if(!$ManifestPath){$ManifestPath=Join-Path $PSScriptRoot 'windows-tests.manifest'}
  Copy-Item -LiteralPath $ManifestPath -Destination $manifest
  & mt.exe '-manifest' $manifest "-outputresource:$copy;#1"
  if($LASTEXITCODE -ne 0){throw 'Cannot prepare temporary Common Controls6 test manifest'}
  Set-Content -LiteralPath $LogPath -Encoding UTF8 -Value ('source_sha256='+$originalHash)
  foreach($filter in $Filters) {
    Add-Content -LiteralPath $LogPath -Encoding UTF8 -Value ('FILTER '+$filter)
    $ErrorActionPreference='Continue'
    $output=@(& $copy $filter '--test-threads=1' 2>&1)
    $code=$LASTEXITCODE
    $ErrorActionPreference='Stop'
    $output | Write-Output
    ($output | Out-String) | Add-Content -LiteralPath $LogPath -Encoding UTF8
    Add-Content -LiteralPath $LogPath -Encoding UTF8 -Value ('test_exit_code='+$code)
    if(-not ($output -match '^test result: ok\. [1-9][0-9]* passed;')){$failed=$true}
    if($code -ne 0){$failed=$true}
  }
} finally {
  Remove-Item -LiteralPath $temporary -Recurse -Force
  if((Get-FileHash -LiteralPath $TestExecutable -Algorithm SHA256).Hash -ne $originalHash){throw 'Original test executable changed'}
}
if($failed){exit 1}
