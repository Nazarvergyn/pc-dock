"""Демо-GUI PC Dock: окно с плитками телефонов поверх протокола демона `pcdockd` (TCP или локальная труба).

    uv run app.py                       # tcp://127.0.0.1:9001
    uv run app.py --addr local:pcdock   # локальная труба
    uv run app.py --fps 15 --token ...

Мышь по плитке: касание (нажатие и протяжка), колесо: прокрутка. Клавиатура идёт на выбранный телефон
(Tab: следующий телефон). Пробел с зажатым Ctrl: разбудить. F1 / F2 / F3: перевести выбранный телефон на USB-аксессуар / ADB / serial.
Заголовок плитки показывает состояние телефона
и подсказку, если нужны действия на телефоне.
"""
import argparse
import io
import sys
from collections import OrderedDict

import pygame

from client import Daemon, RemoteError

# Коды USB HID (страница Keyboard) для клавиш pygame.
KEYMAP = {pygame.K_RETURN: 0x28, pygame.K_ESCAPE: 0x29, pygame.K_BACKSPACE: 0x2A, pygame.K_SPACE: 0x2C,
          pygame.K_RIGHT: 0x4F, pygame.K_LEFT: 0x50, pygame.K_DOWN: 0x51, pygame.K_UP: 0x52}
for i, c in enumerate("abcdefghijklmnopqrstuvwxyz"):
    KEYMAP[getattr(pygame, f"K_{c}")] = 0x04 + i
for i in range(1, 10):
    KEYMAP[getattr(pygame, f"K_{i}")] = 0x1E + i - 1
KEYMAP[pygame.K_0] = 0x27

COLORS = {"ready": (60, 160, 60), "connecting": (120, 120, 120), "appeared": (120, 120, 120), "lost": (90, 90, 90)}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--addr", default="tcp://127.0.0.1:9001")
    ap.add_argument("--token")
    ap.add_argument("--fps", type=float, default=15, help="сколько кадров в секунду просить у телефонов")
    args = ap.parse_args()

    try:
        daemon = Daemon(args.addr, args.token)
    except (OSError, RemoteError, ValueError) as e:
        sys.exit(f"не удалось подключиться к {args.addr}: {e}")

    try:
        run_gui(daemon, args.fps)
    except (OSError, RemoteError, ValueError) as e:
        sys.exit(f"соединение с {args.addr}: {e}")
    finally:
        daemon.close()
        pygame.quit()


# Безопасный верхний предел временного декодирования и общего кэша поверхностей.
MAX_PIXELS = 8 * 1024 * 1024
MAX_TEXTURE_BYTES = 64 * 1024 * 1024
JPEG_SOF = {0xC0, 0xC1, 0xC2}
JPEG_OTHER_SOF = {0xC3, 0xC5, 0xC6, 0xC7, 0xC9, 0xCA, 0xCB, 0xCD, 0xCE, 0xCF}


def jpeg_dimensions(data):
    if not data.startswith(b"\xff\xd8"):
        return None
    pos, dimensions = 2, None
    while pos < len(data) and data[pos] == 0xff:
        while pos < len(data) and data[pos] == 0xff:
            pos += 1
        if pos + 3 > len(data):
            return None
        marker = data[pos]
        pos += 1
        size = int.from_bytes(data[pos:pos + 2], "big")
        if size < 2 or pos + size > len(data):
            return None
        if marker in JPEG_SOF:
            if size < 8 or dimensions is not None:
                return None
            height = int.from_bytes(data[pos + 3:pos + 5], "big")
            width = int.from_bytes(data[pos + 5:pos + 7], "big")
            if not (0 < width <= 8192 and 0 < height <= 8192 and width * height <= MAX_PIXELS):
                return None
            dimensions = (width, height)
        elif marker in JPEG_OTHER_SOF or marker in {0x00, 0xD8, 0xD9, 0xDC}:
            return None
        elif marker == 0xDA:
            return dimensions
        pos += size
    return None


def run_gui(daemon, fps):
    phones = {}          # номер -> сведения
    watched = set()
    notice = ""     # последнее предупреждение фермы (например, «путь adb сейчас недоступен»)
    TRANSPORT_KEYS = {pygame.K_F1: "usb", pygame.K_F2: "adb", pygame.K_F3: "serial"}

    def refresh():
        for d in daemon.request("List").get("details", []):
            phones[d["phone"]] = d

    def on_event(v):
        nonlocal notice, selected, dragging
        p = v.get("phone")
        if v["ev"] == "Appeared":
            phones.setdefault(p, {"phone": p}).update(transport=v["transport"], serial=v["serial"])
        elif v["ev"] == "State":
            phones.setdefault(p, {"phone": p}).update(state=v["state"], hint=v["detail"])
        elif v["ev"] == "Warning":
            notice = v.get("detail", "")
        elif v["ev"] == "Lost":
            phones.pop(p, None)
            watched.discard(p)
            textures.pop(p, None)
            if selected == p:
                selected = None
            if dragging and dragging[0] == p:
                dragging = None

    refresh()

    pygame.init()
    screen = pygame.display.set_mode((1100, 760), pygame.RESIZABLE)
    pygame.display.set_caption("PC Dock: демо")
    font = pygame.font.Font(None, 22)
    selected = None
    textures = OrderedDict()  # номер -> последний Surface
    dragging = None      # (телефон, прямоугольник плитки)
    clock = pygame.time.Clock()

    def tiles():
        ids = sorted(phones)
        n = max(1, len(ids))
        cols = min(n, 4)
        rows = (n + cols - 1) // cols
        w, h = screen.get_width() // cols, screen.get_height() // rows
        return {pid: pygame.Rect((i % cols) * w, (i // cols) * h, w, h) for i, pid in enumerate(ids)}

    running = True
    while running:
        if daemon.closed:
            raise RemoteError(daemon.read_error or "соединение закрыто")
        for event in daemon.drain_events():
            on_event(event)
        layout = tiles()
        for pid, d in phones.items():
            if d.get("state") == "ready" and pid not in watched:
                try:
                    daemon.watch(pid, fps)
                    watched.add(pid)
                except RemoteError:
                    pass
        for ev in pygame.event.get():
            if ev.type == pygame.QUIT:
                running = False
            elif ev.type == pygame.KEYDOWN and ev.key == pygame.K_TAB:
                ids = sorted(phones)
                if ids:
                    selected = ids[(ids.index(selected) + 1) % len(ids)] if selected in ids else ids[0]
            elif ev.type == pygame.KEYDOWN and ev.key in TRANSPORT_KEYS and selected is not None:
                try:
                    daemon.request("SetTransport", phone=selected, transport=TRANSPORT_KEYS[ev.key])
                    notice = ""
                except RemoteError as e:
                    notice = str(e)
            elif ev.type == pygame.KEYDOWN and ev.key == pygame.K_SPACE and ev.mod & pygame.KMOD_CTRL and selected is not None:
                daemon.send("Wake", phone=selected)
            elif ev.type in (pygame.KEYDOWN, pygame.KEYUP) and selected is not None and ev.key in KEYMAP:
                daemon.send("Key", phone=selected, usage=KEYMAP[ev.key], down=ev.type == pygame.KEYDOWN)
            elif ev.type == pygame.MOUSEBUTTONDOWN and ev.button == 1:
                for pid, r in layout.items():
                    if r.collidepoint(ev.pos):
                        selected, dragging = pid, (pid, r)
                        x, y = rel(ev.pos, r, textures.get(pid))
                        daemon.send("TouchEx", phone=pid, cid=0, phase=0, x=x, y=y, width=None, height=None, pressure=0.7)
            elif ev.type == pygame.MOUSEMOTION and dragging and ev.buttons[0]:
                x, y = rel(ev.pos, dragging[1], textures.get(dragging[0]))
                daemon.send("TouchEx", phone=dragging[0], cid=0, phase=1, x=x, y=y, width=None, height=None, pressure=0.7)
            elif ev.type == pygame.MOUSEBUTTONUP and ev.button == 1 and dragging:
                x, y = rel(ev.pos, dragging[1], textures.get(dragging[0]))
                daemon.send("TouchEx", phone=dragging[0], cid=0, phase=2, x=x, y=y, width=None, height=None, pressure=0.7)
                dragging = None
            elif ev.type == pygame.MOUSEWHEEL and selected is not None:
                daemon.send("Scroll", phone=selected, ticks=float(ev.y))

        screen.fill((20, 20, 20))
        for pid, r in layout.items():
            frame = daemon.take_frame(pid)
            if frame and (dimensions := jpeg_dimensions(frame[1])):
                try:
                    surface = pygame.image.load(io.BytesIO(frame[1]), "x.jpg")
                    if surface.get_size() == dimensions:
                        surface = surface.convert()
                        textures.pop(pid, None)
                        textures[pid] = surface
                        total = sum(tex.get_pitch() * tex.get_height() for tex in textures.values())
                        while total > MAX_TEXTURE_BYTES:
                            _, old = textures.popitem(last=False)
                            total -= old.get_pitch() * old.get_height()
                except pygame.error:
                    pass
            tex = textures.get(pid)
            body = r.inflate(-8, -34)
            body.top = r.top + 30
            if tex and body.width > 0 and body.height > 0:
                w, h = tex.get_size()
                k = min(body.width / w, body.height / h)
                scaled = pygame.transform.smoothscale(tex, (max(1, int(w * k)), max(1, int(h * k))))
                screen.blit(scaled, scaled.get_rect(center=body.center))
            d = phones.get(pid, {})
            state = d.get("state", "?")
            pygame.draw.rect(screen, (90, 160, 255) if pid == selected else (60, 60, 60), r.inflate(-2, -2), 2)
            label = f"{pid}  {state}  {d.get('transport') or ''} {d.get('serial') or ''}"
            screen.blit(font.render(label, True, COLORS.get(state, (230, 150, 40))), (r.left + 8, r.top + 6))
            if d.get("hint"):
                hint = font.render(d["hint"][:80], True, (230, 150, 40))
                screen.blit(hint, (r.left + 8, r.bottom - 22))
        if notice:
            screen.blit(font.render(notice[:120], True, (230, 150, 40)), (8, screen.get_height() - 22))
        if not phones:
            screen.blit(font.render("Телефонов нет. Подключите телефон: ферма найдёт его сама.", True, (200, 200, 200)), (20, 20))
        pygame.display.flip()
        clock.tick(60)


def rel(pos, rect, tex):
    """Доли 0..1 в картинке, вписанной в плитку (если кадра ещё нет, от плитки)."""
    body = rect.inflate(-8, -34)
    body.top = rect.top + 30
    if tex and body.width > 0 and body.height > 0:
        width, height = tex.get_size()
        k = min(body.width / width, body.height / height)
        w, h = width * k, height * k
        left, top = body.centerx - w / 2, body.centery - h / 2
    else:
        w, h, left, top = max(1, body.width), max(1, body.height), body.left, body.top
    return min(1.0, max(0.0, (pos[0] - left) / w)), min(1.0, max(0.0, (pos[1] - top) / h))


if __name__ == "__main__":
    main()
