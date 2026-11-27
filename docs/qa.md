# QA-отчёт

Дата: 2026-11-28. Машина: Windows, Amaran Desktop 1.3.00.75 запущен.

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

## Настройки

- Окно открывается, список ламп: `amaran Verge #1` (`Найдено ламп: 1`).
- «Сохранить» пишет `config.json` и скрывает окно; «Отмена» скрывает без записи.
- Подписи, хоткеи, WS URL и чекбокс автозапуска отображаются.

## Память (release)

- После 6 с: Working Set `12.16 МБ`, private `2.02 МБ`.
- После idle-трима (`EmptyWorkingSet`): Working Set `0.93–1.21 МБ`, private `~2 МБ`, 4–6 потоков.

## Тесты

`cargo test` — 10/10 passed: envelope, reply payload, config defaults/round-trip, hotkey parse/format/reject, mock-WS `set_intensity` (42 % → 420) и `get_fixture_list`.

## Не проверено

- Меню трея кликами мыши (проверено косвенно: окна/хоткеи/настройки работают).
- Автозапуск через реестр реальным перезапуском Windows.
- Работа при закрытом Amaran Desktop (ожидаемо: ошибка в тултипе, команды не уходят).
