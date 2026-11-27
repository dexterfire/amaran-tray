# ADR 0002: WebSocket-бэкенд Amaran Desktop (v1, порт 12345)

## Статус

Принято; подтверждено живой проверкой.

## Контекст

`amaran-cli` (MIT) использует WebSocket-формат `version: 1`, порт `60124`, без токена. Встроенные вендорские доки описывают `version: 2`, числовой `client_id`, `token` AES-256-GCM и порт `12345`. Эти описания противоречат друг другу.

На машине Amaran Desktop запущен, но порт `60124` не слушается. В логах Desktop: `[OPENAPI] listener_ready host=0.0.0.0 port=12345` и `127.0.0.1:33782`.

## Проверка

Живой WS-пробник отправил CLI-формат на `ws://127.0.0.1:12345`:

```json
{"version":1,"client_id":"amaran-tray-probe","type":"get_device_list","action":"get_device_list","request":{"type":"get_device_list"}}
```

Ответ `code: 0` и список устройств: `amaran Verge #1`, `node_id: 400Y5-5277C1`, плюс группа `All`.

Вендорский `version: 2` с `token` вернул `invalid fields`; без токена — `invalid fields: ['type','token']`. То есть v2-доки к этому локальному серверу не применимы в текущем виде.

`set_intensity` с `args.intensity = 420` применил 42 %; `get_intensity` вернул `420`. `sleep=true` сохранялся при изменении яркости.

## Решение

Реализовать транспорт по CLI-формату v1 на `ws://127.0.0.1:12345`, без токена:

- `get_fixture_list` — список ламп;
- `get_intensity` — текущая яркость (0–1000);
- `set_intensity` — установка (`процент × 10`).

Порт и URL настраиваются в `config.json` / окне настроек.

## Последствия

- Нет зависимости от `amaran-cli` во время работы; Node не нужен.
- Нужен запущенный Amaran Desktop (он держит listener).
- Если вендор включит обязательный токен/другую версию, транспорт придётся обновить; точка изменения — `src/client.rs` и `src/protocol.rs`.
- Direct BLE не реализован: это отдельный крупный протокол, не нужный при работающем Desktop.
