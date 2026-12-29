blinker для Linux (x86_64, glibc 2.31+: Ubuntu 20.04, Debian 11, Fedora 32 и новее)

Запуск
  Положи файл blinker в постоянное место, например ~/.local/bin, и запусти:
    mkdir -p ~/.local/bin && cp blinker ~/.local/bin/ && ~/.local/bin/blinker
  Ярлык в меню программ он создаст сам.

Что поставить из пакетов системы
  Debian, Ubuntu:  sudo apt install libasound2 ffmpeg curl pulseaudio-utils xdg-utils
  Fedora:          sudo dnf install alsa-lib ffmpeg curl pulseaudio-utils xdg-utils
  Arch:            sudo pacman -S alsa-lib ffmpeg curl libpulse xdg-utils
  ffmpeg         запись экрана, повтор, редактор видео
  pulseaudio-utils (parec, pactl)   звук в записи; работает и с PipeWire
  tesseract-ocr, tesseract-ocr-rus  распознавание текста (по желанию)
  В сессии Wayland для записи ещё gstreamer1.0-tools и gstreamer1.0-pipewire,
  для снимков нужен портал рабочего стола (в GNOME и KDE он уже есть).

Значок в трее
  В GNOME нужно расширение AppIndicator (в Ubuntu уже стоит).

Горячие клавиши
  В X11 работают сразу. В Wayland blinker просит их у рабочего стола. Если он
  этого не умеет, назначь команды в настройках системы: blinker --capture,
  --screen, --last, --record, --gif, --replay, --read-text, --pick.

Журнал: ~/.cache/Blinker/logs/blinker.log

---

blinker for Linux (x86_64, glibc 2.31+: Ubuntu 20.04, Debian 11, Fedora 32 and newer)

Running it
  Put the file blinker somewhere it stays, such as ~/.local/bin, and start it:
    mkdir -p ~/.local/bin && cp blinker ~/.local/bin/ && ~/.local/bin/blinker
  It adds itself to the applications menu.

What to install from your system's packages
  Debian, Ubuntu:  sudo apt install libasound2 ffmpeg curl pulseaudio-utils xdg-utils
  Fedora:          sudo dnf install alsa-lib ffmpeg curl pulseaudio-utils xdg-utils
  Arch:            sudo pacman -S alsa-lib ffmpeg curl libpulse xdg-utils
  ffmpeg         screen recording, the replay, the video editor
  pulseaudio-utils (parec, pactl)   sound in recordings; works with PipeWire too
  tesseract-ocr  text recognition (optional)
  In a Wayland session recording also needs gstreamer1.0-tools and
  gstreamer1.0-pipewire; screenshots need the desktop portal (GNOME and KDE
  have it already).

The tray icon
  GNOME needs the AppIndicator extension (Ubuntu has it).

Hotkeys
  Work right away in X11. In Wayland blinker asks the desktop for them. If the
  desktop can't do that, put these on keys in its settings: blinker --capture,
  --screen, --last, --record, --gif, --replay, --read-text, --pick.

The log: ~/.cache/Blinker/logs/blinker.log
