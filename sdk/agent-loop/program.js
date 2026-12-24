// The model fixture substitutes a validated, numeric input. Both runtimes
// execute this exact asynchronous function body, including the reduction.
const task = __TASK__;
const names = Array.from({ length: task.parts }, (_, i) =>
    "stock-" + task.ticket + "-" + i + ".txt");
const jobs = names.map(file_path => tools.read({ file_path, offset: 1, limit: 2 }));
if (task.price) jobs.push(tools.price({ sku: task.ticket }));
const results = await Promise.all(jobs);
const amounts = results.slice(0, task.parts).map((row, i) => {
    if (row.offset !== 1 || row.totalLines !== 2 || row.lines.length !== 2 ||
        row.lines[0].number !== 1 || row.lines[1].number !== 2 ||
        row.lines[0].text !== names[i]) throw Error("unexpected stock file");
    const count = Number(row.lines[1].text);
    if (!Number.isSafeInteger(count) || count < 0) throw Error("invalid stock");
    return count;
});
const total = amounts.reduce((a, b) => a + b, 0);
const unit_price = task.price ? results[task.parts].cents : null;
if (task.price && (!Number.isSafeInteger(unit_price) || unit_price <= 0)) {
    throw Error("invalid unit price");
}
const value = task.price && task.parts ? total * unit_price : null;
inspect(JSON.stringify({ ticket: task.ticket, amounts, total, unit_price, value }));
