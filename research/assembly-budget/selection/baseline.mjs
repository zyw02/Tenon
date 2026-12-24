process.stdout.write('ready\n')
process.stdin.once('data', line => {
  if (String(line).trim() !== 'end') throw new Error('expected end')
  process.stdin.pause()
})
