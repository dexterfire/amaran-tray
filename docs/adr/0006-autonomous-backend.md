# 0006 — Автономный бэкенд: прямой BLE mesh без Amaran Desktop

Статус: принято, реализация частично (чтение и запись подтверждены живым прогоном 2026-11-29).
Предшественники: [0004](0004-direct-ble.md) (проверка протокола), [0005](0005-bridge.md) (мост).

## Решение

Трей и клиенты больше не зависят от запущенного Amaran Desktop. Источником истины
служит `amaran-bridge`: отдельный процесс на Rust, который держит BLE-связь с лампой
через Mesh Proxy и отдаёт **тот же** WebSocket-протокол `version: 1` на `127.0.0.1:12345`.
Трей, будущая веб-морда и любой тонкий клиент видят одинаковый контракт и не знают,
кто за портом.

Почему не встраивать BLE в трей: бюджет `< 10 МБ` и падение BLE-стека не должны
уносить UI. Сегодня мост занимает ~14 МБ, трей остаётся ~1–2 МБ.

## Найденный и исправленный дефект

Мост поднимался без Desktop и делал Set, но `get_intensity` возвращал `null`:
`Level Status` не приходил вовсе. Лог показал ровно одно уведомление за сессию —
beacon (`0x01`), который код корректно отбрасывает.

Причина — **proxy-фильтр лампы**. Mesh Proxy пропускает в Data Out только PDU,
чьи адреса источника есть в его filter list. Amaran Desktop ставит whitelist
`['0x0001', '0xFFFF']`, и эта настройка переживает его сессию. Наш кадр уходил
с source `0x00FF`: лампа его исполняла, но ответ адресован источнику вне списка
и не пересылался.

Решение: адрес источника стал настраиваемым через `AMARAN_BRIDGE_SRC`
(`src/bin/amaran-bridge.rs`, `source_address()`), по умолчанию — `0x0001`.
Отдельного proxy-filter кадра по-прежнему нет: рабочую конфигурацию даёт
совпадение с уже установленным whitelist.

## Проверка (2026-11-29, живая лампа, Desktop закрыт)

```
[ble] proxy ready
[ble] status 0002 seq 6605: 82080000      → get возвращает 0
[ble] status 0002 seq 6606: 820401        → OnOff Status: on
[ble] status 0002 seq 6607: 82085802      → Level Status 600
```

- `set 60` → `applied: 600`, независимый `get` → `600`. Запись и чтение идут
  без Amaran Desktop.
- `AMARAN_BRIDGE_SRC=1` обязателен на этой лампе; с `0x00FF` ответы не приходят.

## Не проверено

- `sleep` через мост вернул `null` — соответствующий opcode не подтверждён.
- Повторяемость whitelist после factory reset и после первой привязки другой программой.
- Другие модели ламп.
- Длительный обрыв BLE, сон/пробуждение системы.

## Последствия для клиентов

- Один бэкенд, один порт, один контракт. Переключение Desktop ↔ мост —
  вопрос того, кто первым занял `12345`; конфликт двух серверов не разрешается сам.
- Веб-морда и тонкий клиент подключаются к тому же порту; отдельного API не требуется,
  пока протокол покрывает операции.
- `bridge.json` содержит mesh-ключи: он вне репозитория (`.gitignore`) и не попадает в артефакты.

## Отлов трафика Desktop (2026-11-29, 12:12–12:14)

Desktop запущен, лампу включили и поставили 70 % через его WebSocket.
Читался `%APPDATA%\amaran Desktop\logs\mesh-sdk-2026-11-29.log` и `logs\2026-11-29.log`.

### Что подтвердилось

Порядок подключения Desktop, строго по времени:

```
12:13:00.830  proxy login ble_connect_succeeded local_source=0x0001
12:13:00.831  proxy login wait_beacon_start
12:13:00.871  proxy login wait_beacon_result network_id=3E092E7D9653F8CE
12:13:00.871  proxy login send_secure_network_beacon
12:13:00.976  proxy login set_proxy_filter_start addresses=['0x0001','0xFFFF']
12:13:01.010  proxy filter response step=set_type   status=WHITELIST list_size=0
12:13:01.050  proxy filter response step=add_addresses status=WHITELIST list_size=2
12:13:01.051  proxy login set_proxy_filter_success
12:13:01.052  proxy login succeeded
```

Наш мост повторяет эту последовательность, кроме `send_secure_network_beacon`:
позиции 1–2 и 4–8 сделаны, beacon не отправляется — он приходит от лампы
и уже используется для проверки `network_id`.

### Главная находка: лампа живёт в режиме CCT, а не в Generic OnOff

`logs\2026-11-29.log` пишет состояние выхода только в вендорской модели:

```
restore_default_state: LightModeInfo(type=<LightModeType.CCT: 0>,
  info=LightModeCCT(gm=100, cct=3300, intensity=400, sleep=False))
```

Это единственное место, где виден реальный «горит/не горит». Строки
`LightingService` в бандле (`decode_light_mode_hex`, `_destination_address`,
`_resolve_gm_flag`) подтверждают: выход управляется полем режима цвета —
`type`, `gm`, `cct`, `intensity`, `sleep`, — а не `Level Status`/`OnOff Status`.

Наш мост пишет стандартную Generic Level/OnOff. Лампа их принимает и
возвращает числа (`8208b400` для 180), но `LightModeInfo` при этом остаётся
`intensity=0, sleep=True`, и физического света нет. Это и есть объяснение
«работает только с Desktop»: Desktop после подключения восстанавливает
`LightModeCCT`, мост — нет.

### Команды яркости Desktop в лог не пишет

`grep -c` по `set_intensity|level_set|onoff|sleep|Brightness` в mesh-логе — 0.
В логе видны только `getProductInfo`, `getCurrentBleVersion`, `getCurrentMenu`
(по 33–51 вызова) и listen-операции. Сырых байтов кадров нет:
`payload|frame|raw=|hex` — 1 совпадение из 687 строк. То есть байтовый
opcode включения выхода по логам не восстановить.

### Что это значит для дальнейшей работы

Нужен вендорский opcode `set LightModeCCT`. Пути к нему:

1. записать трафик на GATT-уровне (Bleak/`logman`/ETW Bluetooth) при
   переключении яркости в Desktop — даст точные байты;
2. дизассемблировать `mesh_sdk.services.lighting` из Nuitka-сборки
   (сложно: C-компиляция, не байткод);
3. подобрать opcode перебором по вендорской модели `0x0211` на лампе.

`restore_default_state` пишется при каждом подключении — это готовая
точка наблюдения: если мост начнёт писать вендорский режим, в логе Desktop
это будет видно как `intensity` и `sleep`, отличные от нуля.

### Не проверено

- Какие именно байты уходят в лампу при смене яркости в Desktop — не захвачено.
- Отправляется ли `send_secure_network_beacon` мостом и нужен ли он.

## 0007 — Вендорский (Telink) канал света: что восстановлено

Статус: исследование завершено частично; пакеты реализованы в кодеке, на лампе не подтверждены.

### Как Desktop реально включает свет

Лог `logs\2026-11-29.log` и строки бандла `mesh_sdk.services.control` дают поток:

```
ControlService.set_power      -> encode_sleep_packet      -> send_raw_telink_payload
ControlService.set_brightness -> encode_brightness_packet -> send_raw_telink_payload
ControlService.set_cct        -> encode_cct_packet        -> send_raw_telink_payload
```

То есть вывод идёт **не через Generic Level/OnOff**, а вендорными Telink-пакетами
в vendor-модели. Наш мост пишет Generic Level, лампа его подтверждает числами,
но оператор (`LightModeCCT`, `LightModeHSI`) живёт в этом слое.

### Восстановленные константы (таблица строк Nuitka)

```
SLEEP           = 7
BRIGHTNESS      = 6
DIMMING_CURVE   = 8
TELINK_BASE_ACCESS_OPCODE = 0xD0
HEADER: extend(netkey_index=-1, little=True, appkey_index, retry_count, response_max, destination)
```

Формы пакетов (`encode_sleep_packet`, `encode_brightness_packet`):

```
sleep:      [0x00, SLEEP, is_on]
brightness: [intensity_lo, intensity_hi, BRIGHTNESS]
```

Последняя константа — второй октет того же поля, поэтому brightness-пакет
получается ровно 3 байта.

### Что реализовано

`src/mesh.rs`, модуль `vendor`: константы, `sleep_packet`, `brightness_packet`,
`parse_status`. Тесты зелёные (60), сборка чистая.

### Что НЕ подтверждено

- Пакет ни разу не отправлен в лампу: `send_raw_telink_payload` идёт поверх
  vendor-модели `0x0211`, которой мост пока не адресует. Живой прогон
  (Desktop закрыт) проверял только Generic Level: `set 60 -> 600`, чтение `600`,
  статусы `82085802` — это стандартный уровень, не вендорский канал.
- Заголовок Telink (`0xD0` + поля) не проверен на реальном кадре.
- Трафик на GATT-уровне не захвачен: ETW-трассировка требует прав администратора
  (`logman ... -ets` -> «Отказано в доступе»).

### Следующий шаг

Отправить `vendor::brightness_packet` и `vendor::sleep_packet` в vendor-модель
лампы (`dst` = unicast, AID вендорской модели) и посчитать ответ.
Если `LightModeInfo` в логе Desktop начнёт показывать ненулевой `intensity`
при закрытом Desktop — канал найден.

### Живой прогон вендорского канала (Desktop закрыт)

`AMARAN_BRIDGE_SRC=1 AMARAN_BRIDGE_VENDOR=1 amaran-bridge.exe --verbose`

```
set 90 -> applied 900
get    -> {"intensity":900,"sleep":false}
[ble] status 0002 seq 6732: 82088403   <- Level Status 900
[ble] status 0002 seq 6733: 820401     <- OnOff: on
```

Вендорский пакет ушёл в лампу (в логе `[ble] vendor write` ошибки нет),
но ответ ловит по-прежнему Generic Level Status. Вендорский статус не пришёл,
значит vendor-модель `0x0211` мостом ещё не адресуется: пакет уходит в
стандартную модель, где его не понимают.

Канал оставлен opt-in (`AMARAN_BRIDGE_VENDOR=1`), чтобы он не влиял на
работающий Generic-путь. Физический свет при этом не проверен — только
уровень и OnOff в статусах.

## 0008 — Что дал перебор: селектор найден, тело команды — нет

### Найдено перебором 64 селекторов (`probe/sweep.ps1`)

Лампа отвечает **только** на селектор `0x02`:

```
vendor write c21102000701  →  status 0002: c4110200
все остальные 63 значения   →  тишина
```

`0xD0` из бандла оказался неверным прочтением заголовка Telink. Дефолт
переключён на `0x02` (`mesh::vendor::VENDOR_SELECTOR`).

### Тело команды: три варианта, ни один не дал света

`AMARAN_BRIDGE_VENDOR_BODY` выбирает форму тела:

| Вариант | Кадр | Что ответила лампа |
|---|---|---|
| `telink` (было) | `d01102 000701` | только Generic-статусы |
| `id-level` | `c21102 0701` / `c21102 06bc02` | Generic-статусы, вендорского нет |
| `raw` | `c21102 8a02` | Generic-статусы, вендорского нет |

Физический свет **не включился ни в одном варианте**. Единственный
документированный вендорский ответ — `c4110200` на первый вариант, и он
приходит на команду сна, а не на яркость.

### Почему ETW не помог

Трассы поднимались на трёх провайдерах (`BthLEPrepairing`, `Bthmini`,
`BTHPORT`+`BTHUSB`). Все ETL остались по 8192 байта — заголовок без событий.
Bluetooth-провайдеры Windows на этом стеке не отдают GATT-кадры даже с
правами администратора. Захват этим путём закрыт.

### Что проверено без лампы

- `config_model_app_bind` слал `0x801D` — это Model App **Unbind**. Исправлено
  на `0x803D`, добавлен `config_vendor_model_app_bind` (`0x8044`).

### Открытый вопрос

Формат тела вендорской команды неизвестен. Лампа принимает кадр к обработке
(вендорский статус приходит), но не исполняет яркость. Без захвата кадров
Desktop на уровне BLE остаётся перебор форм тела — либо реверс
`mesh_sdk.services.lighting` из Nuitka-сборки.
