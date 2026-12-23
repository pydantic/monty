import { test } from 'vitest'

import { _osFunctionNames } from '../native-addon.js'
import { OS_FUNCTION_NAMES } from '../ts/osCalls.js'
import { t } from './assertions.js'

test('OS_FUNCTION_NAMES lists every call an os handler can receive', () => {
  t.deepEqual([...OS_FUNCTION_NAMES].sort(), _osFunctionNames().sort())
})
