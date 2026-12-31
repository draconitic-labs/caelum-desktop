// Checks Caelum's time zone names against Qt: build like
// zones.cpp, run with LANG=en_US.UTF-8 > zones-check.txt,
// then CAELUM_QT_ZONES=zones-check.txt cargo test -p caelum-shell --lib
// -- --ignored datetime::tests::qt_zone_names.
#include <QCoreApplication>
#include <QTimeZone>
#include <QTextStream>
#include <QDateTime>
// For each zone and two instants (December and June 2026): whether the long
// name at the instant is the daylight name exactly when isDaylightTime, and
// the abbreviation, offset and long name, for checking Caelum's table.
int main(int argc, char **argv)
{
    QCoreApplication app(argc, argv);
    QTextStream out(stdout);
    const QDateTime ts[2] = {QDateTime(QDate(2026, 12, 13), QTime(1, 0), QTimeZone::UTC), QDateTime(QDate(2026, 6, 13), QTime(1, 0), QTimeZone::UTC)};
    int bad = 0;
    for (const QByteArray &id : QTimeZone::availableTimeZoneIds()) {
        QTimeZone z(id);
        for (const QDateTime &t : ts) {
            const QString l = z.displayName(t, QTimeZone::LongName);
            const QString want = z.isDaylightTime(t) ? z.displayName(QTimeZone::DaylightTime, QTimeZone::LongName) : z.displayName(QTimeZone::StandardTime, QTimeZone::LongName);
            if (l != want) { ++bad; if (bad < 15) out << "MISMATCH " << id << ' ' << t.toString(Qt::ISODate) << " got=" << l << " want=" << want << '\n'; }
            out << id << '\t' << t.toSecsSinceEpoch() << '\t' << z.offsetFromUtc(t) << '\t' << z.isDaylightTime(t) << '\t' << z.abbreviation(t) << '\t' << l << '\t' << z.displayName(t, QTimeZone::ShortName) << '\t' << z.displayName(t, QTimeZone::OffsetName) << '\n';
        }
    }
    out << "BAD " << bad << '\n';
}
