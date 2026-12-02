"""Клиент протокола демонов PC Dock на чистом Питоне (без зависимостей).

Протокол: sdk/docs/protocol.md. Пакет в потоковых трубах: u32 длина (little-endian, считая байт типа и тело),
байт типа, тело. Тип 0 — JSON, 1 — видеокадр, 2 — звук, 3 — данные файла, 4 — вложение прогона.
"""
import json
import socket
import struct
import threading
from collections import OrderedDict, deque

PROTOCOL = 1
KIND_JSON, KIND_VIDEO, KIND_AUDIO, KIND_FILE = 0, 1, 2, 3
MAX_PACKET = 32 * 1024 * 1024
MAX_JPEG = 8 * 1024 * 1024
VIDEO_HEADER = 22
MAX_EVENTS = 512


class RemoteError(Exception):
    pass


def _open(addr):
    """tcp://host:port | host:port | local:имя (локальная труба)."""
    if addr.startswith("local:"):
        name = addr[6:]
        if hasattr(socket, "AF_UNIX"):
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                s.connect("\0" + name)           # Linux: абстрактное пространство имён
            except OSError:
                s.close()
                s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                s.connect("/tmp/" + name)        # macOS: файл в /tmp
            return s.makefile("rwb", buffering=0), s
        f = open(r"\\.\pipe" + "\\" + name, "r+b", buffering=0)   # Windows: именованный канал
        return f, f
    host, _, port = addr.removeprefix("tcp://").rpartition(":")
    s = socket.create_connection((host, int(port)))
    s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    return s.makefile("rwb", buffering=0), s


class Daemon:
    def __init__(self, addr, token=None):
        self._io, self._sock = _open(addr)
        self._wlock = threading.Lock()
        self._lock = threading.Lock()
        self._next = 1
        self._pending = {}
        self._events = deque()
        self._event_bytes = 0
        self._frames = OrderedDict()
        self._frame_phones = set()
        self._frame_bytes = 0
        self.closed = False
        self.read_error = None
        try:
            kind, body = self._read()
            self.hello = json.loads(body) if kind == KIND_JSON else {}
            if self.hello.get("ev") != "Hello":
                raise RemoteError("сервер не прислал Hello")
            if self.hello.get("protocol") != PROTOCOL:
                raise RemoteError(f"версия протокола сервера {self.hello.get('protocol')}, клиент знает {PROTOCOL}")
            threading.Thread(target=self._reader, daemon=True).start()
            if token:
                self.request("Auth", token=token)
        except Exception:
            self.close()
            raise

    def drain_events(self):
        with self._lock:
            events = self._events
            self._events = deque()
            self._event_bytes = 0
            return events

    def watch(self, phone, fps):
        with self._lock:
            self._frame_phones.add(phone)
        try:
            return self.request("Watch", phone=phone, fps=fps)
        except Exception:
            with self._lock:
                self._frame_phones.discard(phone)
                self._drop_frame(phone)
            raise

    def take_frame(self, phone):
        with self._lock:
            return self._drop_frame(phone)

    def _drop_frame(self, phone):
        frame = self._frames.pop(phone, None)
        if frame is not None:
            self._frame_bytes -= len(frame[1])
        return frame

    def _keep_frame(self, phone, seq, jpeg):
        self._drop_frame(phone)
        while len(self._frames) >= 32 or self._frame_bytes + len(jpeg) > MAX_PACKET:
            self._drop_frame(next(iter(self._frames)))
        self._frames[phone] = (seq, jpeg)
        self._frame_bytes += len(jpeg)

    def _read(self):
        head = self._read_exact(4)
        (n,) = struct.unpack("<I", head)
        if not 0 < n <= MAX_PACKET:
            raise ValueError(f"недопустимая длина пакета: {n}")
        kind = self._read_exact(1)[0]
        size = n - 1
        if kind == KIND_VIDEO and not VIDEO_HEADER < size <= VIDEO_HEADER + MAX_JPEG:
            raise ValueError(f"недопустимая длина видеокадра: {size}")
        return kind, self._read_exact(size)

    def _read_exact(self, size):
        data = bytearray()
        while len(data) < size:
            chunk = self._io.read(size - len(data))
            if not chunk:
                raise ConnectionError("соединение закрыто")
            data.extend(chunk)
        return bytes(data)

    def _reader(self):
        try:
            while True:
                kind, body = self._read()
                if kind == KIND_VIDEO:
                    phone, seq = struct.unpack_from("<IQ", body)
                    with self._lock:
                        if self.closed:
                            return
                        if phone in self._frame_phones:
                            self._keep_frame(phone, seq, body[VIDEO_HEADER:])
                elif kind == KIND_JSON:
                    message = json.loads(body)
                    if not isinstance(message, dict):
                        raise ValueError("ответ демона должен быть объектом")
                    with self._lock:
                        if self.closed:
                            return
                        if "id" in message:
                            slot = self._pending.pop(message["id"], None)
                            if slot:
                                slot[1].append(message)
                                slot[0].set()
                        else:
                            if message.get("ev") == "Lost":
                                phone = message.get("phone")
                                self._frame_phones.discard(phone)
                                self._drop_frame(phone)
                            if len(self._events) >= MAX_EVENTS or self._event_bytes + len(body) > 4 * 1024 * 1024:
                                raise ValueError("очередь событий переполнена")
                            self._events.append(message)
                            self._event_bytes += len(body)
        except (OSError, ValueError, TypeError) as e:
            self.read_error = str(e)
        finally:
            self.close()

    def send(self, op, **fields):
        """Команда без ответа."""
        self._write(KIND_JSON, json.dumps({"op": op, **fields}).encode())

    def send_binary(self, kind, payload):
        self._write(kind, payload)

    def _write(self, kind, payload):
        if len(payload) >= MAX_PACKET:
            raise ValueError("пакет превышает 32 МиБ")
        with self._wlock:
            data = memoryview(struct.pack("<IB", 1 + len(payload), kind) + payload)
            while data:
                written = self._io.write(data)
                if not written:
                    raise ConnectionError("соединение закрыто")
                data = data[written:]

    def request(self, op, timeout=10, **fields):
        """Команда с ответом: назначает id и ждёт ответ с тем же id."""
        slot = (threading.Event(), [])
        with self._lock:
            if self.closed:
                raise RemoteError("соединение закрыто")
            rid, self._next = self._next, self._next + 1
            self._pending[rid] = slot
        try:
            self._write(KIND_JSON, json.dumps({"op": op, "id": rid, **fields}).encode())
            if not slot[0].wait(timeout) or not slot[1]:
                raise RemoteError("соединение закрыто" if self.closed else "нет ответа")
        finally:
            with self._lock:
                self._pending.pop(rid, None)
        reply = slot[1][0]
        if reply.get("ev") == "Error":
            raise RemoteError(reply.get("detail", ""))
        return reply

    def close(self):
        with self._lock:
            if self.closed:
                return
            self.closed = True
            for event, _ in self._pending.values():
                event.set()
            self._pending.clear()
            self._events.clear()
            self._event_bytes = 0
            self._frames.clear()
            self._frame_phones.clear()
            self._frame_bytes = 0
        if isinstance(self._sock, socket.socket):
            try:
                self._sock.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
        for stream in (self._io, self._sock):
            try:
                stream.close()
            except OSError:
                pass
