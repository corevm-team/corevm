# Compare unsigned hex as fixed-width strings, without floating-point rounding.
function address(s) {
    if (length(s) < 8 || length(s) > 16 || s !~ /^[[:xdigit:]]+$/) {
        invalid = 1
        return ""
    }
    return "x" substr("0000000000000000", 1, 16-length(s)) tolower(s)
}
BEGIN {
    first = address(lo)
    last = address(hi)
    slot = "0000:00:06.0"
}
{
    if (NF < 3 || $2 != ":" || split($1, bounds, "-") != 2) { invalid = 1; next }
    a = address(bounds[1])
    b = address(bounds[2])
    if (a > b) { invalid = 1; next }
    if (b == "x0000000000000000") { masked = 1; next }
    if (a > last || b < first) next
    owner = $0
    sub(/^[[:space:]]*[^[:space:]]+[[:space:]]+:[[:space:]]+/, "", owner)
    if (owner ~ /^PCI Bus [[:xdigit:]]{4}:[[:xdigit:]]{2}$/) {
        if (a > first || b < last) invalid = 1
    } else if (owner == slot) {
        if (a != first || b != last || ++own > 1) invalid = 1
    } else if (owner ~ /^[[:xdigit:]]{4}:[[:xdigit:]]{2}:[01][[:xdigit:]][.][0-7]$/ ||
               owner == "reserved" || owner == "System RAM") {
        other = 1
    } else invalid = 1
}
END {
    if (invalid) print "UNKNOWN"
    else if (masked || !NR) print "NOT_VISIBLE"
    else if (other) print "FOREIGN"
    else if (own) print "EXACT"
    else print "NOT_VISIBLE"
}
