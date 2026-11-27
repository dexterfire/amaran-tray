# Amaran Tray — инструкции проекта

Репозиторий: https://github.com/dexterfire/amaran-tray (public, MIT).

## Что это

Крошечная Windows-утилита: трей, поповер с яркостью, глобальные хоткеи ±10 % для лампы Aputure Amaran через локальный WebSocket Amaran Desktop. Стек: Rust + `native-windows-gui` + `tungstenite`, без Node/Electron. Лицензия MIT.

## Жёсткие ограничения

- Windows-only; Direct BLE не портируется.
- Idle-память: < 10 МБ Working Set (текущий замер ~1 МБ после trim, ~2 МБ private).
- Один ползунок яркости; CCT/HSI/эффекты — вне v1.
- Portable `config.json` рядом с `.exe`; автозапуск через `HKCU\...\Run`.
- Не менять зависимости и не добавлять тяжёлые UI-фреймворки без явного согласования.
- Протокол: CLI-формат `version: 1` на `ws://127.0.0.1:12345`; вендорский v2/token не используется (см. `docs/adr/0002-backend.md`).

## Оркестрация

| Агент | Когда вызывать | Артефакт |
|---|---|---|
| `docs-devlog` | после изменения поведения, перед релизом, при обновлении README/ADR | `docs/devlog/YYYY-MM-DD.md`, README/GLOSSARY |
| `code-reviewer` | перед merge/релизом, после нетривиальных правок | отчёт `BLOCKER/MAJOR/MINOR/NIT` + PASS/FAIL |
| `winui-designer` | при запросе «современный UI», жалобе на «вид 1998», выборе WinUI 3 vs Direct2D | `docs/ui/winui-plan.md` |

Пайплайн:

1. Изменение кода → `cargo test` + `cargo build --release`.
2. `code-reviewer` (независимо, read-only) → исправить BLOCKER/MAJOR.
3. `docs-devlog` → обновить devlog/README/ADR.
4. UI-изменения → `winui-designer` (спека) → согласование памяти → реализация → скриншоты/QA.
5. Только после PASS и зелёных проверок — commit/push.

Правила делегирования:

- Не запускать `winui-designer` с правом менять `src/**`; сначала спека.
- `code-reviewer` не редактирует код; его отчёт — вход для оркестратора.
- `docs-devlog` не трогает `src/**` и `LICENSE`.
- Конфликт «WinUI 3 vs < 10 МБ» всегда выносить пользователю, не усреднять.
- Статус UI-решения: ожидает выбора пользователя (WinUI 3 vs Direct2D Fluent); до выбора `src/app.rs` не переписывать.

## Команды

```powershell
cargo test
cargo build --release
```

Бинарь: `target\release\amaran-tray.exe` (~0.4 МБ). Конфиг и `icon.ico` — рядом.

## Проверка перед завершением

- [ ] `cargo test` зелёный.
- [ ] `cargo build --release` без предупреждений.
- [ ] Живой тест: хоткей ±10 %, ползунок, `sleep` не ломается.
- [ ] Память после idle-трима < 10 МБ.
- [ ] `code-reviewer` = PASS.
- [ ] Devlog обновлён.
- [ ] Лицензии/attribution не нарушены.

## Лицензирование

- Проект: MIT (`LICENSE`).
- Сторонние crates: только permissive (MIT/Apache-2.0); список — `THIRD_PARTY_LICENSES.md`.
- Протокол исследован по MIT-проекту `theontho/amaran-cli`; код не копировался, attribution в `LICENSE`/README.
