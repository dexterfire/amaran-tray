# Amaran Tray

Крошечная утилита для Windows: иконка в трее, один ползунок яркости и глобальные хоткеи `+10 %` / `−10 %` для лампы Aputure Amaran. Работает через локальный WebSocket Amaran Desktop, без Node/Electron.

**EN:** Amaran Tray is a tiny Windows tray utility for Aputure Amaran lights — a brightness slider in a tray popover plus two global ±10 % hotkeys over the local Amaran Desktop WebSocket. No Node/Electron runtime, portable `config.json` next to the `.exe`, roughly 1 MB idle working set after trim, Windows 10/11 x64 only, brightness only (no CCT/HSI/effects), MIT licensed.

## Что умеет

- левый клик по иконке — поповер с ползунком яркости 0–100 % (instant-apply); повторный клик закрывает;
- глобальные хоткеи `Ctrl+Alt+↑` / `Ctrl+Alt+↓` (переназначаются в настройках);
- выбор лампы один раз: правый клик → «Настройки...» → список ламп из Amaran Desktop;
- автозапуск: вопрос при первом запуске, позже — переключатель в настройках;
- portable-конфиг `config.json` рядом с `.exe`;
- один экземпляр: повторный запуск завершается сразу (мьютекс `Local\AmaranTray`);
- idle-память: 0.9–1.2 МБ Working Set после trim (через 3 с после старта), ~2.07 МБ private; с открытым поповером 7.53 МБ WS / 2.39 МБ private.

## Требования

- Windows 10/11 x64;
- запущенный **Amaran Desktop** (локальный WS на `ws://127.0.0.1:12345`);
- лампа сопряжена с Amaran Desktop.

## Сборка

```powershell
cargo build --release
```

Готовый файл: `target\release\amaran-tray.exe` (~0.41 МБ). Положите его в любую папку пользователя вместе с `config.json` (создаётся при первом запуске) и, по желанию, `icon.ico` (иначе используется системная иконка). Права администратора не нужны.

## Использование

1. Запустите `amaran-tray.exe` (Amaran Desktop уже запущен).
2. Правый клик по иконке → «Настройки...» → выберите лампу → «Сохранить».
3. Левый клик — ползунок яркости. `Ctrl+Alt+↑` / `Ctrl+Alt+↓` — шаг ±10 %.
4. В настройках можно сменить хоткеи (нажмите сочетание в поле), WS URL и автозапуск.

## Конфиг

`config.json` рядом с `.exe`:

```json
{
  "ws_url": "ws://127.0.0.1:12345",
  "node_id": "400Y5-5277C1",
  "device_name": "amaran Verge #1",
  "step": 10,
  "hotkeys": { "increase": "Ctrl+Alt+Up", "decrease": "Ctrl+Alt+Down" },
  "autostart": false,
  "asked_autostart": true
}
```

`node_id` — стабильный идентификатор лампы; `device_name` только для отображения.

## Протокол

Используется CLI-формат `amaran-cli` (WebSocket JSON, `version: 1`): `get_fixture_list`, `get_intensity`, `set_intensity` с `args.intensity = процент × 10` (0–1000). Токен не требуется. Вендорский `version: 2` с `token` — другой протокол и здесь не используется. Подробности и доказательства — в `docs/adr/0002-backend.md`.

## Ограничения

- только Windows; Direct BLE не портирован;
- нужен запущенный Amaran Desktop;
- только яркость: CCT/HSI/эффекты/сцены не входят в v1;
- если хоткей занят другой программой, он не регистрируется (ошибка в тултипе трея);
- повторный запуск молча завершается: сообщения «утилита уже запущена» нет;
- при смене порта/адреса WS поправьте `ws_url` в настройках.

## Проверка

`cargo test` — 16 passed, 0 failed: `protocol` 3 (envelope v1, вложенный и плоский reply), `client` 3 (mock-WS `set_intensity` 42 % → 420, `get_fixture_list`, `get_intensity` без request-эха), `config` 4 (дефолты, round-trip, save/load файла, clamp шага), `hotkeys` 6 (parse/format/reject, hex VK, требование модификатора или F-клавиши). `cargo build --release` — без предупреждений.

Живой QA на лампе `amaran Verge #1` (2026-11-28): клик по трею открывает и закрывает поповер, второй экземпляр выходит, хоткей `0 % → 10 % → 0 %`, поповер и настройки отрисовываются, состояние `sleep` при смене яркости сохраняется, хоткей `3 % → 13 %` и ползунок `4 % → 40 → 3 %`. Подробности — `docs/qa.md`.

## Лицензия

MIT. Логика протокола исследована по MIT-проекту [theontho/amaran-cli](https://github.com/theontho/amaran-cli); код этого проекта написан заново. Сторонние crates — только permissive (MIT/Apache-2.0/BSD/Unlicense), полный список в `THIRD_PARTY_LICENSES.md`, текст Apache-2.0 в `LICENSES/Apache-2.0.txt`.

Проект не аффилирован с Aputure, Sidus или Amaran; товарные знаки принадлежат их владельцам.

