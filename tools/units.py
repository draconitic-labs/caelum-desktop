"""Generates crates/caelum-shell/src/widgets/launcher/runners/units/table.rs,
the unit table of Caelum's Unit Converter port, from kunitconversion's
category sources: every makeUnit call with its arguments evaluated (the
i18n wrappers give their English text). Usage:
  python3 -I units.py <kunitconversion>/src > table.rs"""
import math, re, sys, os, json

SRC = sys.argv[1]
CATS = ["Length","Area","Volume","Temperature","Velocity","Mass","Pressure","Energy","Currency","Power","Time",
        "FuelEfficiency","Density","WeightPerArea","Acceleration","Angle","Frequency","Force","ThermalConductivity",
        "ThermalFlux","ThermalGeneration","Voltage","ElectricalCurrent","ElectricalResistance","Permeability","BinaryData"]
FILES = {"Length":"length","Area":"area","Volume":"volume","Temperature":"temperature","Velocity":"velocity","Mass":"mass",
         "Pressure":"pressure","Energy":"energy","Currency":"currency","Power":"power","Time":"timeunit",
         "FuelEfficiency":"fuel_efficiency","Density":"density","WeightPerArea":"weight_per_area","Acceleration":"acceleration",
         "Angle":"angle","Frequency":"frequency","Force":"force","ThermalConductivity":"thermal_conductivity",
         "ThermalFlux":"thermal_flux","ThermalGeneration":"thermal_generation","Voltage":"voltage",
         "ElectricalCurrent":"electrical_current","ElectricalResistance":"electrical_resistance",
         "Permeability":"permeability","BinaryData":"binary_data"}

def tokens(s):
    i = 0
    out = []
    while i < len(s):
        c = s[i]
        if c.isspace():
            i += 1
        elif s.startswith('//', i):
            i = s.index('\n', i)
        elif c == '"':
            j = i + 1
            buf = ''
            while s[j] != '"':
                if s[j] == '\\':
                    nxt = s[j+1]
                    buf += {'n': '\n', 't': '\t', '"': '"', '\\': '\\'}.get(nxt, nxt)
                    j += 2
                else:
                    buf += s[j]; j += 1
            out.append(('str', buf)); i = j + 1
        elif c == "'":
            j = s.index("'", i + 1)
            out.append(('str', s[i+1:j])); i = j + 1
        elif c.isdigit() or (c == '.' and s[i+1].isdigit()):
            m = re.match(r'[0-9.]+(?:[eE][+-]?[0-9]+)?', s[i:])
            out.append(('num', float(m.group(0)))); i += len(m.group(0))
        elif c.isalpha() or c == '_':
            m = re.match(r'[A-Za-z_][A-Za-z_0-9:]*', s[i:])
            out.append(('id', m.group(0))); i += len(m.group(0))
        else:
            out.append(('op', c)); i += 1
    return out

# QLocale::territoryToString in Qt 6.11 (from the reference oracle) where it
# differs from the spaced enum name.
TERRITORY = {'CzechRepublic': 'Czechia', 'HongKong': 'Hong Kong SAR China', 'Turkey': 'T\u00fcrkiye'}
def territory(name):
    return TERRITORY.get(name) or re.sub(r'(?<=[a-z])(?=[A-Z])', ' ', name)

class P:
    def __init__(self, t): self.t, self.i = t, 0
    def peek(self): return self.t[self.i] if self.i < len(self.t) else (None, None)
    def take(self): x = self.t[self.i]; self.i += 1; return x
    def expect(self, v): k, x = self.take(); assert x == v, (x, v, self.t[self.i-5:self.i+5])
    def args(self):
        self.expect('(')
        a = []
        if self.peek()[1] == ')':
            self.take(); return a
        while True:
            a.append(self.expr())
            k, x = self.take()
            if x == ')': return a
            assert x == ',', x
    def expr(self):
        v = self.term()
        while self.peek()[1] in ('+', '-'):
            op = self.take()[1]; r = self.term()
            v = v + r if op == '+' else v - r
        return v
    def term(self):
        v = self.unary()
        while self.peek()[1] in ('*', '/'):
            op = self.take()[1]; r = self.unary()
            v = v * r if op == '*' else v / r
        return v
    def unary(self):
        if self.peek()[1] == '-':
            self.take(); return -self.unary()
        return self.atom()
    def atom(self):
        k, x = self.take()
        if k == 'str':
            while self.peek()[0] == 'str':
                x += self.take()[1]
            return x
        if k == 'num': return x
        if x == '(':
            v = self.expr(); self.expect(')'); return v
        if k == 'id':
            if x == 'new':
                k2, cls = self.take(); a = self.args(); return ('new', cls, a)
            if x in ('i18n', 'i18nc', 'ki18nc', 'QStringLiteral', 'QLatin1String', 'QLatin1Char', 'QString', 'QChar', 'u'):
                a = self.args(); return a[-1]
            if x in ('ki18ncp', 'i18ncp'):
                a = self.args(); return (a[-2], a[-1])
            if x == 'qSNaN':
                self.args(); return float('nan')
            if x in ('M_PI',): return math.pi
            if x in ('pow', 'qPow'):
                a = self.args(); return a[0] ** a[1]
            if x == 'QLocale::territoryToString' or x == 'QLocale::countryToString':
                a = self.args(); return a[0]
            if x.startswith('QLocale::'):
                return territory(x.split('::')[1])
            if x in ('true', 'false'): return x == 'true'
            if self.peek()[1] == '(':
                a = self.args(); return ('call', x, a)
            return ('id', x)
        raise ValueError(x)

units = []
for ci, cat in enumerate(CATS):
    s = open(os.path.join(SRC, FILES[cat] + '.cpp')).read()
    body = s[s.index('::makeCategory()'):]
    T = tokens(body)
    starts = [(i, T[i+3][1]) for i in range(len(T) - 4)
              if T[i] == ('id', 'd') and T[i+1][1] == '-' and T[i+2][1] == '>' and T[i+3][1] in ('addUnit', 'addCommonUnit', 'addDefaultUnit')]
    for (i, how) in starts:
        p = P(T); p.i = i + 4
        (a,) = p.args()
        assert a[0] == 'call' and a[1] == 'UnitPrivate::makeUnit', a[:2]
        inner = a[2]
        kind = 'Linear'
        if len(inner) == 1 and inner[0][0] == 'new':
            kind = inner[0][1].replace('UnitPrivate', '')
            inner = inner[0][2]
        cat_id, unit_id, mult, symbol, desc, syn, _sym, real, integer = inner[:9]
        extra = inner[9:]
        units.append(dict(cat=ci, id=unit_id[1], mult=mult, symbol=symbol, desc=desc, syn=[x for x in syn.split(';') if x],
                          real=real, one=integer[0], many=integer[1], kind=kind, extra=extra,
                          common=how != 'addUnit', default=how == 'addDefaultUnit'))
d = dict(cats=CATS, units=units)

# Rust output
def q(s):
    return '"' + s.replace('\\', '\\\\').replace('"', '\\"') + '"'
def f(x):
    if isinstance(x, str) and x == 'nan' or (isinstance(x, float) and math.isnan(x)):
        return 'f64::NAN'
    r = repr(float(x))
    return r if ('e' in r or '.' in r) else r + '.0'
kinds = {'Linear': 'Linear', 'BinaryPowerOfTwo': 'Pow2', 'Decibel': 'Decibel', 'Celsius': 'Celsius', 'Fahrenheit': 'Fahrenheit',
         'Delisle': 'Delisle', 'Newton': 'Newton', 'Reaumur': 'Reaumur', 'Romer': 'Romer', 'Beaufort': 'Beaufort',
         'Photo': 'Photo', 'Radians': 'Radians'}
print('// Generated from kunitconversion v6.32.0 (ef6e3a3) by tools/units.py: do not edit.')
print('use super::{Kind, UnitDef};')
print()
print('/// The categories in `KUnitConversion::CategoryId` order.')
print('pub const CATEGORIES: [&str; %d] = [%s];' % (len(d['cats']), ', '.join(q(c) for c in d['cats'])))
print()
print('/// Every unit, in the order each category adds them.')
print('pub static UNITS: [UnitDef; %d] = [' % len(d['units']))
for u in d['units']:
    kind = 'Fuel(%s)' % ('true' if u['extra'] and u['extra'][0] else 'false') if u['kind'] == 'Fuel' else kinds[u['kind']]
    print('    UnitDef { cat: %d, mult: %s, symbol: %s, syn: &[%s], real: %s, one: %s, many: %s, kind: Kind::%s, common: %s },' % (
        u['cat'], f(u['mult']), q(u['symbol']), ', '.join(q(s) for s in u['syn']), q(u['real']), q(u['one']), q(u['many']), kind,
        'true' if u['common'] else 'false'))
print('];')
