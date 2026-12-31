# Qt's own QChar::category over the BMP: the letter (L*) and decimal
# digit (Nd) ranges that QChar::isLetter/isDigit test, per UTF-16 unit.
import ctypes
q = ctypes.CDLL('libQt6Core.so.6')
cat = q._ZN5QChar8categoryEDi
cat.restype = ctypes.c_int
cat.argtypes = [ctypes.c_uint32]
ver = q._ZN5QChar21currentUnicodeVersionEv
ver.restype = ctypes.c_int
assert cat(ord('A')) == 14 and cat(ord('a')) == 15 and cat(ord('0')) == 3, (cat(65), cat(48))
def ranges(pred):
    out, start = [], None
    for c in range(0x10000):
        p = pred(cat(c))
        if p and start is None:
            start = c
        if not p and start is not None:
            out.append((start, c - 1)); start = None
    if start is not None:
        out.append((start, 0xFFFF))
    return out
letters = ranges(lambda k: 14 <= k <= 18)
digits = ranges(lambda k: k == 3)
print('// version enum', ver(), 'letters', len(letters), 'digits', len(digits))
def emit(name, rs):
    print(f'pub const {name}: &[(u16, u16)] = &[')
    line = '   '
    for a, b in rs:
        item = f' (0x{a:04X}, 0x{b:04X}),'
        if len(line) + len(item) > 100:
            print(line); line = '   '
        line += item
    print(line)
    print('];')
emit('LETTERS', letters)
emit('DIGITS', digits)
