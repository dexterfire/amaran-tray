# QA-отчёт

Дата: 2026-11-28. Машина: Windows, Amaran Desktop 1.3.00.75 запущен. Лампа: `amaran Verge #1`, `node_id 400Y5-5277C1`.

## Канал

- `60124` не слушается; `12345` слушает процесс `amaran Desktop` (PID 5212).
- `ws://127.0.0.1:12345` принимает CLI-формат `version: 1` без токена.
- `get_device_list` → `amaran Verge #1`, `node_id=400Y5-5277C1`, группа `All`.
- `get_sleep` → `true`; `get_intensity` → `30` (3 %).

## Запись

- `set_intensity 30` (idempotent) → `data: 30`; состояние не изменилось.
- Хоткей `Ctrl+Alt+Up`: `30 → 130`; `get_intensity` подтвердил `130`; `sleep` остался `true`.
- Восстановление: `set_intensity 30`, `set_sleep true`; итог `30 / true`.
- Ползунок: `TBM_SETPOSNOTIFY` 4 → `get_intensity 40`; возврат на 3 → `30`; `sleep=true`.

## Трей и запуск

- Левый клик по иконке трея открывает поповер; повторный клик по иконке закрывает его (`toggle_popup`, `src/app.rs:98`, `src/app.rs:150`). Замер: поповер виден после первого клика, скрыт после второго, процесс жив. Защита от двойного открытия: повторный показ в течение 250 мс после скрытия игнорируется (`src/app.rs:155-160`).
- Второй экземпляр завершается сразу: мьютекс `Local\AmaranTray`, при `ERROR_ALREADY_EXISTS` процесс выходит до создания окон и иконки (`src/app.rs:773-777`). Замер: `secondInstanceAlive=false`, второй трей не появился, сообщения пользователю нет.
- Хоткей с нуля: `0 → 100 → 0` единиц интенсивности (0 % → 10 % → 0 %), `sleep=true` сохранился; после сохранения настроек яркость перечитывается через `get_intensity` (`src/app.rs:442-444`).

## Настройки

- Окно открывается, список ламп: `amaran Verge #1` (`Найдено ламп: 1`).
- «Сохранить» пишет `config.json` и скрывает окно; «Отмена» скрывает без записи.
- Подписи, хоткеи, WS URL и чекбокс автозапуска отображаются.
- Окно создаётся на старте (`src/app.rs:1050-1054`) и только показывается по команде меню; при старте без сохранённой лампы открывается автоматически (`src/app.rs:1080-1084`).

## Память (release)

- После 6 с: Working Set `12.16 МБ`, private `2.02 МБ`.
- После idle-трима (`EmptyWorkingSet` через 3 с после старта, `src/app.rs:1087-1090`): Working Set `0.91–1.21 МБ`, private `~2.07 МБ`, 4–6 потоков.
- С открытым поповером: Working Set `7.53 МБ`, private `2.39 МБ` (живой замер). Причина прироста не профилировалась; бюджет `< 10 МБ` соблюдён.

## Тесты

`cargo test` — 16 passed, 0 failed: `protocol` 3, `client` 3, `config` 4, `hotkeys` 6.

- `protocol`: envelope `version: 1` (тип/action/node_id/args/request), вложенный payload `{"data":{"data":420}}`, плоский `{"data":420}`.
- `client`: mock-WS `set_intensity` 42 % → 420, `get_fixture_list` (2 лампы), `get_intensity` без request-эха.
- `config`: дефолты при пустом JSON, round-trip `node_id`/`device_name`/`autostart`, save/load файла (`step` 25 + `node_id`), clamp шага (`0 → 1`, `200 → 100`).
- `hotkeys`: `Ctrl+Alt+Up`, `Shift+F5` и `Win+B`, формат модификаторов, отказ на неизвестной клавише, требование модификатора или F-клавиши, hex-VK (`Ctrl+0xBB`, отказ на `0xFFFF`).

`cargo build --release` — Finished, без предупреждений; `amaran-tray.exe` = 434 176 байт (~0.41 МБ).

## Лицензии

- `THIRD_PARTY_LICENSES.md` — 49 crates, все permissive (MIT / Apache-2.0 / BSD-2-Clause / Unlicense); GPL/AGPL не линкуется.
- `r-efi` (triple-license) не линкуется на Windows; `memchr` используется по MIT.
- Текст Apache-2.0 — `LICENSES/Apache-2.0.txt`.

## Исправления после ревью (commit `b959795`)

- **MAJOR: ошибки хоткеев больше не теряются.** Регистрация пишет в отдельное поле `hotkey_error` (`src/app.rs:94`, `501-507`), транспортная ошибка остаётся в `last_error`; в тултипе трея `hotkey_error` имеет приоритет (`src/app.rs:325`). `Settings::populate` больше не пишет в строку статуса (`src/app.rs:733-748`), поэтому сообщение не затирается при обновлении списка ламп; при скрытии окна статус сохраняется, пока ошибка не снята (`src/app.rs:367-368`).
  Замер: `decrease = "Ctrl+Alt+Nope"` → настройки показывают `хоткей Ctrl+Alt+Nope: unknown key: nope` и остаются открытыми (скриншот `probe/settings_error2.png`).
- **Хоткеи снимаются на время открытых настроек.** `open_settings` вызывает `unregister_hotkeys()` и ставит флаг `settings_hotkeys_suspended` (`src/app.rs:349-350`); `hide_settings` и `save_settings` регистрируют заново (`src/app.rs:361-364`, `453-454`).
  Замер: трей-меню → «Настройки», затем `Ctrl+Alt+Up` → `intensity 200 → 200`, лампа не изменилась.
- **«Выход» в меню трея.** Пункт меню только шлёт `PostMessageW(WM_APP+2)` (`src/app.rs:120`), обработчик вызывает `stop_thread_dispatch()` уже вне `TrackPopupMenu` (`src/app.rs:1081-1082`).
  Замер: после «Выход» процесс завершился (`aliveAfterExit=false`).
- **Поповер сохраняет `pending`.** `show_popup` берёт `pending` в приоритете над `current` и не сбрасывает его (`src/app.rs:170-181`); `hide_popup` по-прежнему досылает отложенное значение (`src/app.rs:206`). Подтверждено кодом, живой замер не снимался → `UNVERIFIED`.

## Не проверено

- Автозапуск через реестр реальным перезапуском Windows → `UNVERIFIED`.
- Работа при закрытом Amaran Desktop (ожидаемо: ошибка в тултипе, команды не уходят) → `UNVERIFIED`.
- Другие модели ламп и другие прошивки Amaran Desktop → `UNVERIFIED`.
- Повторная регистрация хоткеев после закрытия настроек живым нажатием не проверялась → `UNVERIFIED`.
- Сохранение `pending` при переоткрытии поповера подтверждено только кодом → `UNVERIFIED`.
- Причина роста памяти до 7.53 МБ с открытым поповером (не профилировалось).
