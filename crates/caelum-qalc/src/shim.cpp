// KDE's calculator engine (plasma-workspace 6.8.4,
// runners/calculator/qalculate_engine.cpp) over the installed libqalculate,
// behind a C interface for caelum-qalc's main. The evaluation is the same
// code with QString replaced by std::string; the lock (QalculateLock) is
// main's, which calls abort, start_control and stop_control in the same
// order.
#include <libqalculate/Calculator.h>
#include <libqalculate/Function.h>
#include <libqalculate/MathStructure.h>
#include <libqalculate/Variable.h>

#include <cstdlib>
#include <cstring>
#include <exception>
#include <map>
#include <string>

namespace {

bool has_error()
{
    while (CALCULATOR->message()) {
        if (CALCULATOR->message()->type() == MESSAGE_ERROR) {
            CALCULATOR->clearMessages();
            return true;
        }
        CALCULATOR->nextMessage();
    }
    return false;
}

bool check_valid_before(const std::string &expression, const EvaluationOptions &search_eo)
{
    bool b_valid = false;
    if (!b_valid)
        b_valid = (expression.find_first_of(OPERATORS NUMBERS PARENTHESISS) != std::string::npos);
    if (!b_valid)
        b_valid = CALCULATOR->hasToExpression(expression, false, search_eo);
    if (!b_valid) {
        std::string str = expression;
        CALCULATOR->parseSigns(str);
        b_valid = (str.find_first_of(OPERATORS NUMBERS PARENTHESISS) != std::string::npos);
        if (!b_valid) {
            size_t i = str.find_first_of(SPACES);
            MathStructure m;
            if (!b_valid) {
                CALCULATOR->parse(&m, str, search_eo.parse_options);
                if (!has_error() && (m.isUnit() || m.isFunction() || (m.isVariable() && (i != std::string::npos || m.variable()->isKnown()))))
                    b_valid = true;
            }
        }
    }
    return b_valid;
}

const std::map<std::string, int> s_commonBaseMappings = {
    {"roman", BASE_ROMAN_NUMERALS},
    {"time", BASE_TIME},
    {"bin", BASE_BINARY},
    {"oct", BASE_OCTAL},
    {"dec", BASE_DECIMAL},
    {"duo", 12},
    {"hex", BASE_HEXADECIMAL},
    {"sexa", BASE_SEXAGESIMAL},
    {"pi", BASE_PI},
    {"e", BASE_E},
    {"sqrt2", BASE_SQRT2},
    {"golden", BASE_GOLDEN_RATIO},
    {"supergolden", BASE_SUPER_GOLDEN_RATIO},
    {"unicode", BASE_UNICODE},
    {"bijective", BASE_BIJECTIVE_26},
    {"b26", BASE_BIJECTIVE_26},
    {"fp16", BASE_FP16},
    {"fp32", BASE_FP32},
    {"fp64", BASE_FP64},
    {"fp80", BASE_FP80},
    {"fp128", BASE_FP128},
    {"sexa2", BASE_SEXAGESIMAL_2},
    {"sexa3", BASE_SEXAGESIMAL_3},
    {"latitude", BASE_LATITUDE},
    {"latitude2", BASE_LATITUDE_2},
    {"longitude", BASE_LONGITUDE},
    {"longitude2", BASE_LONGITUDE_2},
    {"bcd", BASE_BINARY_DECIMAL},
};

// QalculateEngine::findPrefix; the prefix arrives lower-cased.
bool find_prefix(const std::string &basePrefix, int *base, std::string *customBase)
{
    if (basePrefix.empty()) {
        return true;
    }
    auto it = s_commonBaseMappings.find(basePrefix);
    if (it != s_commonBaseMappings.end()) {
        *base = it->second;
        return true;
    }
    if (basePrefix.rfind("base", 0) == 0) {
        *base = BASE_CUSTOM;
        *customBase = basePrefix.substr(4);
        return true;
    }
    return false;
}

void replace_all(std::string &s, const std::string &from, const std::string &to)
{
    for (size_t at = s.find(from); at != std::string::npos; at = s.find(from, at + to.size())) {
        s.replace(at, from.size(), to);
    }
}

std::string evaluate(const std::string &expression, bool *isApproximate, int base, const std::string &customBase)
{
    if (expression.empty()) {
        return {};
    }
    std::string input = expression;
    replace_all(input, "£", "GBP");
    replace_all(input, "¥", "JPY");
    replace_all(input, "$", "USD");
    replace_all(input, "€", "EUR");

    EvaluationOptions eo;
    eo.auto_post_conversion = POST_CONVERSION_BEST;
    eo.keep_zero_units = false;
    eo.parse_options.angle_unit = ANGLE_UNIT_RADIANS;
    eo.structuring = STRUCTURING_SIMPLIFY;
    eo.approximation = APPROXIMATION_APPROXIMATE;
    if (!check_valid_before(expression, eo)) {
        return {};
    }
    CALCULATOR->setPrecision(16);
    if (base == BASE_CUSTOM) {
        EvaluationOptions eo;
        eo.parse_options.base = 10;
        eo.approximation = APPROXIMATION_TRY_EXACT;
        MathStructure m = CALCULATOR->calculate(customBase, eo);
        if (m.isNumber() && (m.number().isPositive() || m.number().isInteger()) && (m.number().isGreaterThan(1) || m.number().isLessThan(-1))) {
            CALCULATOR->setCustomOutputBase(m.number());
        } else {
            base = BASE_DECIMAL;
        }
    }
    MathStructure result = CALCULATOR->calculate(input, eo);
    PrintOptions po;
    po.base = base;
    po.number_fraction_format = FRACTION_DECIMAL;
    po.indicate_infinite_series = false;
    po.use_all_prefixes = false;
    po.use_denominator_prefix = true;
    po.negative_exponents = false;
    po.lower_case_e = true;
    po.base_display = BASE_DISPLAY_NORMAL;
    po.use_unicode_signs = true;
    po.interval_display = INTERVAL_DISPLAY_SIGNIFICANT_DIGITS;
    result.format(po);
    std::string printed = result.print(po);
    if (isApproximate) {
        *isApproximate = result.isApproximate();
    }
    return printed;
}

} // namespace

extern "C" {

// QalculateEngine's constructor.
int caelum_qalc_init()
{
    try {
        new Calculator();
        CALCULATOR->terminateThreads();
        CALCULATOR->loadGlobalDefinitions();
        CALCULATOR->loadLocalDefinitions();
        CALCULATOR->loadGlobalCurrencies();
        CALCULATOR->loadExchangeRates();
        return 1;
    } catch (const std::exception &) {
        return 0;
    }
}

int caelum_qalc_known_function(const char *name)
{
    return CALCULATOR->getFunction(name) != nullptr;
}

void caelum_qalc_abort()
{
    CALCULATOR->abort();
}

void caelum_qalc_start_control(int milliseconds)
{
    CALCULATOR->startControl(milliseconds);
}

void caelum_qalc_stop_control()
{
    CALCULATOR->stopControl();
}

// CalculatorRunner::calculate: `prefix` is the text before `=` when the
// runner found a base prefix (null otherwise). Returns a malloc'd UTF-8
// string, empty when there is no result.
char *caelum_qalc_evaluate(const char *expression, const char *prefix, int *approximate)
{
    int base = 10;
    std::string customBase;
    if (prefix) {
        find_prefix(prefix, &base, &customBase);
    }
    std::string result;
    bool isApproximate = false;
    try {
        result = evaluate(expression, &isApproximate, base, customBase);
    } catch (const std::exception &) {
        result.clear();
    }
    *approximate = isApproximate ? 1 : 0;
    return strdup(result.c_str());
}

void caelum_qalc_free(char *s)
{
    free(s);
}
}
