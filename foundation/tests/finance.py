"""Reservations are fixed worst-case micro-USD, independent of token reports."""
import json
import subprocess as sp
import unittest
import integration

TERMS='mission 10\nlead 1 1\ncoder 6 6\nadvisor 3 3\nsandbox 10\n'


class Finance(unittest.TestCase):
    setUp=integration.Mission.setUp
    git=integration.Mission.git
    call=integration.Mission.call
    start=integration.Mission.start
    unchanged=integration.Mission.unchanged

    def status(self):
        return json.loads(sp.check_output([integration.APP,'status','--json'],cwd=self.root))

    def settle(self,event,amount,ok):
        result=sp.run([integration.APP,'settle',str(event),str(amount)],cwd=self.root,
                      capture_output=True,timeout=5)
        self.assertEqual(result.returncode==0,ok)
        self.assertGreaterEqual(result.returncode,0)

    def test_settlement(self):
        self.start(finance=TERMS+'warn 70\n')
        self.settle(2,0,False)
        self.call('run')
        self.assertIn('threshold',self.call('usage'))
        self.settle(4,1,False)
        self.settle(5,-1,False)
        self.settle(5,7,True)
        self.settle(5,2,False)
        self.assertIsNone(self.status()['actualMicrousd'])
        self.settle(2,0,True)
        self.settle(9,3,True)
        self.assertEqual(self.status()['actualMicrousd'],10)
        self.assertIn('exceeded',self.call('usage'))
        self.assertEqual(self.status()['reservedMicrousd'],10)
        self.assertEqual(self.status()['requests'],3)
        self.assertEqual(self.status()['phase'],'merged')
        (self.m/'receipt-9').write_bytes((self.m/'receipt-5').read_bytes())
        self.assertIsNone(self.status()['actualMicrousd'])
        self.assertIn('Invalid receipt',self.call('usage'))

    def test_settlement_without_terms(self):
        self.start()
        self.call('run')
        self.settle(5,0,False)
        self.assertIsNone(self.status()['actualMicrousd'])

    def test_exact(self):
        self.start(finance=TERMS)
        self.assertIn('micro-USD',self.call('plan'))
        self.call('run')
        status=self.status()
        self.assertEqual(status['reservedMicrousd'],10)
        self.assertIsNone(status['cost'])
        self.assertIn('10 / 10 micro-USD',self.call('usage'))

    def test_mission(self):
        self.start(finance=TERMS.replace('mission 10','mission 9'))
        self.call('run',False)
        self.assertEqual(self.status()['reservedMicrousd'],7)
        self.assertFalse((self.m/'input-9').exists())
        self.unchanged()

    def test_adapter(self):
        self.start(finance=TERMS.replace('sandbox 10','sandbox 6'))
        self.call('run',False)
        self.assertFalse((self.m/'input-5').exists())
        self.unchanged()

    def test_failed_dispatch_and_restart(self):
        self.start(finance=TERMS.replace('10','50'),coder='exit 17')
        for _ in range(2):
            self.call('run',False)
            self.assertEqual(self.status()['reservedMicrousd'],7)
            self.assertEqual(self.status()['requests'],2)

    def test_invalid(self):
        for invalid in ['',TERMS+'coder 0 0',TERMS.replace('1 1','-1 1'),
                        TERMS.replace('6 6','6 18446744073709551615'),
                        TERMS.replace('lead 1 1',''),TERMS+'unlisted 1']:
            (self.root/'policy/finance').write_text(invalid)
            self.call('setup',False)
            self.assertFalse(self.m.exists())

    def test_policy_edit(self):
        self.start(finance=TERMS)
        (self.root/'policy/finance').write_text(TERMS.replace('10','100'))
        self.call('run',False)
        self.assertFalse(self.status()['policyMatches'])
        self.assertFalse((self.m/'input-5').exists())


if __name__=='__main__':
    unittest.main()
