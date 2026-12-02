# PC Dock для Android

Телефон передаёт экран и звук на ПК и принимает ввод. Хостом служит `pcdockd`. Подготовку устройства и ПК см. в [инструкции по транспортам](../../sdk/docs/transports.md).

| Путь | Что работает на телефоне | Что нужно |
|---|---|---|
| USB-аксессуар (AOA) | Компаньон PC Dock. MediaProjection захватывает экран, USB HID принимает ввод. | Установить APK, подтвердить запуск приложения для USB-аксессуара и разрешить запись экрана. |
| ADB | Серверный процесс от пользователя shell. Ферма копирует APK и запускает процесс при подключении. | Включить отладку по USB, подтвердить ПК, запустить сервер ADB на ПК и указать APK хосту. |

Для быстрого поиска на экране включите «PC Dock — дерево экрана» в специальных возможностях Android. Служба кэширует дерево и геометрию экрана. При недоступном кэше поиск по ADB использует `uiautomator dump`. В AOA без ADB набор команд ограничен возможностями компаньона, включая только системную кнопку `home` из команды `Button`.

В AOA разрешение на захват сохраняется на время жизни проекции. После остановки трансляции или перезапуска приложения разрешите запись заново. AOA захватывает звук приложений на Android 10+, ADB — на Android 11+. Захват компаньона сохраняет системную громкость телефона.

## Сборка

Из корня репозитория, с JDK 17 и Android SDK:

```sh
cd devices/android/app-screencast
./gradlew :app:assembleDebug :server-adb:assembleDebug
./gradlew :lib-protocol:test :lib-dock:testDebugUnitTest :app:testDebugUnitTest :server-adb:testDebugUnitTest
```

- AOA: `adb install -r app/build/outputs/apk/debug/app-debug.apk`.
- ADB: передайте `server-adb/build/outputs/apk/debug/server-adb-debug.apk` демону через `--server-apk` или `PCDOCK_SERVER_APK`.

## Документы

- [Протокол ПК ↔ Android v2](PROTOCOL.md) — пакеты, ввод, медиа и команды компаньону.
- [Действующие решения](DECISIONS.md) — границы компонентов и выбор транспорта.
- [Ручная проверка](TESTING.md), [результаты](STATUS.md) и [план](ROADMAP.md).
