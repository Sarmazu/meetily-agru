# Проверки владения сессией и уведомлений

## Адресные native-тесты Windows

В Developer PowerShell с Rust1.88 и Windows SDK сначала собрать тесты через
`cargo test --no-run --locked -p meetily --lib --release --features vulkan`.
Не запускать все тесты подряд: некоторые относятся к моделям/аудиоустройствам.

Тестовый `app_lib-*.exe` может импортировать `TaskDialogIndirect` без manifest
Common Controls6. Это дало Windows exit `0xC0000139` до входа в тесты. Скрипт
`run-native-tests.ps1` копирует только указанный test exe в новый временный каталог,
добавляет `windows-tests.manifest` утилитой SDK `mt.exe`, выполняет только три
разрешённых семейства синтетических тестов и удаляет свою копию. Оригинальный exe
проверяется по SHA256 до/после и не изменяется. Система и установленный Meetily
не модифицируются. UNC manifest копируется локально, поскольку SDK `mt.exe`
не смог прочесть его прямо через WSL UNC.

```powershell
.\scripts\recording-session-tests\run-native-tests.ps1 `
  -TestExecutable '<target>\release\deps\app_lib-<hash>.exe' `
  -LogPath '<synthetic-log-path>' `
  -Filters 'database::repositories::transcript::tests','audio::recording_session::tests','audio::recording_commands::live_command_tests::actual_ack_requires_matching_committed_meeting_before_releasing_session'
```

Фильтр без реально прошедших тестов считается ошибкой, даже при коде процесса0.
Compiled и executed результаты фиксируются отдельно в отчёте истории.

Фильтры `notifications::actions::tests`, `notifications::activation::tests` и
`notifications::windows::tests` проверяют синтетическую активацию и маршрутизацию.
Доставку уведомлений в установленном приложении проверяют отдельно.
