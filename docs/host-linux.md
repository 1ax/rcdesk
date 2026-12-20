# Ubuntu/Linux host

Поддерживается Ubuntu 24.04+ x86_64 с активной графической X11-сессией. Wayland/PipeWire, экран входа, трей и самообновление относятся к поздним этапам.

## Установка и автозапуск

```bash
sudo apt install ./rcdesk-linux-x86_64.deb
rcdesk-host autostart on
rcdesk-host autostart status
journalctl --user -u rcdesk
```

`autostart on|restore` создаёт `~/.config/systemd/user/rcdesk.service`, выполняет `systemctl --user daemon-reload` и `enable --now rcdesk.service`. Требуются `DISPLAY` или `WAYLAND_DISPLAY` и доступная пользовательская шина (`XDG_RUNTIME_DIR`). Для X11 unit сохраняет текущие `DISPLAY` и `XAUTHORITY`, чтобы захват работал и после создания нового user-manager при повторном входе в GUI. Unit запускает `rcdesk-host serve --server wss://rcdesk.app/ws`; менять сервер можно в `~/.local/share/rcdesk/settings.json`.

```bash
rcdesk-host autostart off
sudo apt remove rcdesk
```

Удаление пакета не удаляет пользовательские данные. После обновления пакета перезапустите активный unit: `systemctl --user restart rcdesk`. Команда `rcdesk-host autostart restore` обновляет unit из пользовательской GUI-сессии, если автозапуск не был явно выключен.

## Пути и права

- данные, устройство и настройки: `$XDG_DATA_HOME/rcdesk`, по умолчанию `~/.local/share/rcdesk`;
- служебное состояние и журналы обновления: `$XDG_STATE_HOME/rcdesk`, по умолчанию `~/.local/state/rcdesk`;
- ручной `serve` пишет в stderr, systemd-сервис — в пользовательский journal;
- принимаемые файлы: `XDG_DOWNLOAD_DIR`, иначе `~/Downloads`.

Каталоги данных/журналов получают режим `0700`, учётные данные устройства — `0600`.

## Сборка пакета

```bash
cargo build --locked --release -p rcdesk-host
bash installer/linux/build-deb.test.sh
bash installer/linux/build-deb.sh target/release "$(bash infra/cargo-version.sh Cargo.toml)" deb-out
```

Для проверки установки, обновления и удаления нужны Ubuntu и `dpkg-deb`; сам скрипт не требует дополнительных Rust-зависимостей.
