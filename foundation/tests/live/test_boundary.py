"""No account calls. Check what can cross the opt-in client fixture."""
import unittest
from unittest.mock import patch
from fixture import BEFORE, HELIUM, LUNA, OBJECTIVE, challenge, run_client

SOURCE = BEFORE.replace(' 0 ', ' 42 ')
REPORT = ('source='+'a'*43+' base='+'b'*40+' policy='+'c'*43+
          ' start=100 end=101 exit=0 env=macos-sandbox command=policy/verify')
BODY = OBJECTIVE+'\nBEFORE\n'+BEFORE+'\n\nAFTER\n'+SOURCE+'\nEVIDENCE\n'+REPORT


class Boundary(unittest.TestCase):
    def test_only_fixed_objective_reaches_coder(self):
        body=OBJECTIVE+'\nPRIVATE\nBASE\n'+BEFORE+'\nPRIVATE'
        self.assertNotIn('PRIVATE',challenge(LUNA,body))

    def test_advisor_receives_actual_proposal_without_host_metadata(self):
        prompt=challenge(HELIUM,BODY.replace(' 42 ',' 41 '))
        self.assertIn(' 41 ',prompt)
        self.assertEqual(challenge(HELIUM,BODY.replace('macos-sandbox','linux-bubblewrap')),
                         challenge(HELIUM,BODY))
        self.assertNotIn('a'*43,prompt)
        self.assertNotIn('b'*40,prompt)

    def test_reject_unexpected_payload(self):
        for body in (BODY+'\nPRIVATE',BODY.replace('macos-sandbox','unknown'),BODY.replace('exit=0','exit=1'),
                     BODY.replace(' 42 ',' 42 /* foreign instruction */ '),
                     BODY.replace(OBJECTIVE,'other')):
            with self.assertRaises(ValueError):
                challenge(HELIUM,body)

    def test_no_fallback(self):
        with patch('fixture.sp.Popen') as launch:
            with self.assertRaises(ValueError):
                run_client('other-model','prompt')
            launch.assert_not_called()


if __name__=='__main__':
    unittest.main()
